use std::{
    cell::{Cell, RefCell},
    ffi::{c_char, c_int, c_long, c_void},
    mem::transmute,
    ptr::{null, null_mut},
    sync::{
        OnceLock,
        atomic::{AtomicIsize, Ordering},
    },
    thread::LocalKey,
};

use rustpython_vm::{
    AsObject, Context, PyObject, PyObjectRef, PyRef, PyResult, VirtualMachine,
    builtins::{PyModule, PyModuleDef, PyModuleSlots},
};

use crate::{
    abi::*,
    address::{AddressMap, map},
    bridge::{
        self, arg, borrowed, borrowed_object, enter, finish, guard, incref, new_ref, object,
        status, take_error, text,
    },
    cast::{call1, call2},
    heap,
    types::{invoke, module_function},
};

pub struct Extension {
    pub name: &'static str,
    init: unsafe extern "C" fn() -> *mut Object,
}

include!(concat!(env!("OUT_DIR"), "/extensions.rs"));

impl Extension {
    pub const fn new(name: &'static str, init: unsafe extern "C" fn() -> *mut c_void) -> Self {
        Self {
            name,
            init: unsafe {
                transmute::<
                    unsafe extern "C" fn() -> *mut c_void,
                    unsafe extern "C" fn() -> *mut Object,
                >(init)
            },
        }
    }
}

static ADDED: OnceLock<&'static [Extension]> = OnceLock::new();

pub fn add_extensions(extensions: &'static [Extension]) -> Result<(), &'static [Extension]> {
    ADDED.set(extensions)
}

fn extensions() -> impl Iterator<Item = &'static Extension> {
    EXTENSIONS
        .iter()
        .chain(ADDED.get().copied().unwrap_or_default())
}

pub fn extension_names() -> impl Iterator<Item = &'static str> {
    extensions().map(|extension| extension.name)
}

thread_local! {
    static MODULES: RefCell<AddressMap<usize>> = const { RefCell::new(map()) };
    static STATES: RefCell<AddressMap<usize>> = const { RefCell::new(map()) };
    static DEFS: RefCell<AddressMap<usize>> = const { RefCell::new(map()) };
    static CONTEXT: Cell<Option<&'static str>> = const { Cell::new(None) };
    static EXTENSIONS_ALLOWED: Cell<bool> = const { Cell::new(true) };
    static EXTENSION_BLOCKED: Cell<bool> = const { Cell::new(false) };
}

fn lookup_ptr<T>(table: &'static LocalKey<RefCell<AddressMap<usize>>>, key: usize) -> *mut T {
    table
        .with_borrow(|map| map.get(&key).copied())
        .map_or(null_mut(), |value| value as *mut T)
}

pub fn set_extensions_allowed(allowed: bool) -> bool {
    EXTENSIONS_ALLOWED.replace(allowed)
}

pub fn take_extension_blocked() -> bool {
    EXTENSION_BLOCKED.replace(false)
}

#[cfg(target_family = "wasm")]
pub fn run_constructors() {
    unsafe extern "C" {
        fn __wasm_call_ctors();
    }
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe { __wasm_call_ctors() });
}

#[cfg(not(target_family = "wasm"))]
pub fn run_constructors() {}

pub fn module_defs(ctx: &Context) -> Vec<&'static PyModuleDef> {
    rustpython_vm::common::static_cell! {
        static BUILT: Vec<&'static PyModuleDef>;
        static BUILT_ADDED: Vec<&'static PyModuleDef>;
    }
    run_constructors();
    if rustpython_vm::sim::mutated(rustpython_vm::sim::Mutation::DefsPerInterpreter) {
        return extensions().map(|ext| define(ctx, ext)).collect();
    }
    let build = |list: &'static [Extension]| list.iter().map(|ext| define(ctx, ext)).collect();
    let built = BUILT.get_or_init(|| build(EXTENSIONS));
    let added = ADDED
        .get()
        .map_or(&[][..], |added| BUILT_ADDED.get_or_init(|| build(added)));
    built.iter().chain(added).copied().collect()
}

fn define(ctx: &Context, extension: &'static Extension) -> &'static PyModuleDef {
    Box::leak(Box::new(PyModuleDef {
        name: ctx.intern_str(extension.name),
        doc: None,
        methods: &[],
        slots: PyModuleSlots {
            create: Some(create),
            exec: None,
        },
    }))
}

fn missing_error(
    vm: &VirtualMachine,
    phase: &str,
    name: &str,
) -> rustpython_vm::builtins::PyBaseExceptionRef {
    take_error().unwrap_or_else(|| {
        vm.new_system_error(format!(
            "{phase} of {name} failed without raising an exception"
        ))
    })
}

fn create(
    vm: &VirtualMachine,
    spec: &PyObject,
    def: &'static PyModuleDef,
) -> PyResult<PyRef<PyModule>> {
    if !EXTENSIONS_ALLOWED.get() {
        EXTENSION_BLOCKED.set(true);
        let stop = vm.new_exception_empty(vm.ctx.exceptions.system_exit.to_owned());
        drop(vm.stopped.replace(Some(stop.clone())));
        vm.fuel.set(0);
        return Err(stop);
    }
    run_constructors();
    let name = def.name.as_str();
    let extension = extensions()
        .find(|extension| extension.name == name)
        .ok_or_else(|| {
            vm.new_import_error(
                format!("the C extension {name} is not compiled in"),
                vm.ctx.new_str(name),
            )
        })?;
    let module = enter(vm, || {
        CONTEXT.set(Some(extension.name));
        let result = unsafe { (extension.init)() };
        CONTEXT.set(None);
        if result.is_null() {
            return Err(missing_error(vm, "initialization", name));
        }
        if unsafe { (*result).ty } == bridge::PyModuleDef_Type.get() {
            multi_phase(vm, result.cast(), name, spec)
        } else {
            finish(vm, result)
        }
    })?;
    module.downcast::<PyModule>().map_err(|_| {
        vm.new_system_error(format!("initialization of {name} did not return a module"))
    })
}

fn multi_phase(vm: &VirtualMachine, def: *mut ModuleDef, name: &str, spec: &PyObject) -> PyResult {
    let mut creator = None;
    let mut slot = unsafe { (*def).slots };
    while !slot.is_null() && unsafe { (*slot).slot } != 0 {
        match unsafe { (*slot).slot } {
            MOD_EXEC | MOD_MULTIPLE_INTERPRETERS | MOD_GIL => {}
            MOD_CREATE => creator = Some(unsafe { (*slot).value }),
            other => {
                return Err(vm.new_import_error(
                    format!("{name} has module slot {other}, which the C API does not run yet"),
                    vm.ctx.new_str(name),
                ));
            }
        }
        slot = unsafe { slot.add(1) };
    }
    let pointer = match creator {
        Some(creator) => {
            let creator = unsafe {
                transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(*mut Object, *mut ModuleDef) -> *mut Object,
                >(creator)
            };
            let pointer = unsafe { call2(creator, borrowed(vm, spec), def) };
            if pointer.is_null() {
                return Err(missing_error(vm, "creation", name));
            }
            adopt(vm, def, pointer)?
        }
        None => new_module(vm, def, name)?,
    };
    let module = arg(vm, pointer)?;
    if !vm.is_none(spec) {
        module.set_attr("__spec__", spec.to_owned(), vm)?;
    }
    let mut slot = unsafe { (*def).slots };
    while !slot.is_null() && unsafe { (*slot).slot } != 0 {
        if unsafe { (*slot).slot } == MOD_EXEC {
            let exec = unsafe {
                transmute::<*mut c_void, unsafe extern "C" fn(*mut Object) -> c_int>((*slot).value)
            };
            if unsafe { call1(exec, pointer) } != 0 {
                return Err(missing_error(vm, "execution", name));
            }
        }
        slot = unsafe { slot.add(1) };
    }
    Ok(module)
}

fn add_methods(
    vm: &VirtualMachine,
    target: &PyObject,
    address: usize,
    mut method: *mut MethodDef,
) -> PyResult<()> {
    while !method.is_null() && !unsafe { (*method).name }.is_null() {
        let key = text(unsafe { (*method).name }).unwrap_or("?");
        let entry = method as usize;
        let f = module_function(vm, target, key, move |vm, args| {
            invoke(
                vm,
                entry as *const MethodDef,
                null_mut(),
                &|_| address as *mut Object,
                args,
            )
        })?;
        target.set_attr(vm.ctx.intern_str(key), f, vm)?;
        method = unsafe { method.add(1) };
    }
    Ok(())
}

fn new_module(vm: &VirtualMachine, def: *mut ModuleDef, name: &str) -> PyResult<*mut Object> {
    let doc = text(unsafe { (*def).doc }).map(|doc| vm.ctx.new_str(doc));
    let module = vm.new_module(name, vm.ctx.new_dict(), doc);
    let pointer = new_ref(vm, module.as_object());
    unsafe { incref(pointer) };
    adopt(vm, def, pointer)
}

fn adopt(vm: &VirtualMachine, def: *mut ModuleDef, pointer: *mut Object) -> PyResult<*mut Object> {
    let module = arg(vm, pointer)?;
    let address = pointer as usize;
    add_methods(vm, module.as_object(), address, unsafe { (*def).methods })?;
    let size = unsafe { (*def).size };
    if size > 0 {
        STATES.with_borrow_mut(|states| {
            states.insert(address, heap::allocate(size.unsigned_abs(), true) as usize)
        });
    }
    MODULES.with_borrow_mut(|modules| modules.insert(def as usize, address));
    DEFS.with_borrow_mut(|defs| defs.insert(address, def as usize));
    Ok(pointer)
}

static DEFINITIONS: AtomicIsize = AtomicIsize::new(0);

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyModuleDef_Init(def: *mut ModuleDef) -> *mut Object {
    unsafe {
        if (*def).base.index == 0 {
            (*def).base.base.ty = bridge::PyModuleDef_Type.get();
            (*def).base.base.refcnt = 1;
            (*def).base.index = DEFINITIONS.fetch_add(1, Ordering::Relaxed) + 1;
        }
    }
    def.cast()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyModule_Create2(def: *mut ModuleDef, _version: c_int) -> *mut Object {
    guard(null_mut(), |vm| {
        let name = CONTEXT
            .take()
            .or_else(|| text(unsafe { (*def).name }))
            .unwrap_or("?");
        new_module(vm, def, name)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyModule_FromDefAndSpec2(
    def: *mut ModuleDef,
    _spec: *mut Object,
    version: c_int,
) -> *mut Object {
    unsafe { PyModule_Create2(def, version) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyModule_ExecDef(_module: *mut Object, _def: *mut ModuleDef) -> c_int {
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn PyModule_GetState(module: *mut Object) -> *mut c_void {
    lookup_ptr(&STATES, module as usize)
}

#[unsafe(no_mangle)]
pub extern "C" fn PyState_FindModule(def: *mut ModuleDef) -> *mut Object {
    lookup_ptr(&MODULES, def as usize)
}

#[unsafe(no_mangle)]
pub extern "C" fn PyState_AddModule(module: *mut Object, def: *mut ModuleDef) -> c_int {
    MODULES.with_borrow_mut(|modules| modules.insert(def as usize, module as usize));
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn PyModule_GetDict(module: *mut Object) -> *mut Object {
    borrowed_object(|vm| {
        Ok(arg(vm, module)?
            .dict()
            .map(Into::into)
            .unwrap_or_else(|| vm.ctx.new_dict().into()))
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn PyModule_GetNameObject(module: *mut Object) -> *mut Object {
    object(|vm| arg(vm, module)?.get_attr("__name__", vm))
}

fn add_attr(
    module: *mut Object,
    name: *const c_char,
    caller: &str,
    value: impl FnOnce(&VirtualMachine) -> PyResult<PyObjectRef>,
) -> c_int {
    status(|vm| {
        let module = arg(vm, module)?;
        let value = value(vm)?;
        let name =
            text(name).ok_or_else(|| vm.new_system_error(format!("{caller}() needs a name")))?;
        module.set_attr(vm.ctx.intern_str(name), value, vm)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn PyModule_AddObjectRef(
    module: *mut Object,
    name: *const c_char,
    value: *mut Object,
) -> c_int {
    add_attr(module, name, "PyModule_AddObjectRef", |vm| arg(vm, value))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyModule_AddObject(
    module: *mut Object,
    name: *const c_char,
    value: *mut Object,
) -> c_int {
    let result = PyModule_AddObjectRef(module, name, value);
    if result == 0 {
        unsafe { bridge::decref(value) };
    }
    result
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyModule_Add(
    module: *mut Object,
    name: *const c_char,
    value: *mut Object,
) -> c_int {
    let result = PyModule_AddObjectRef(module, name, value);
    unsafe { bridge::xdecref(value) };
    result
}

#[unsafe(no_mangle)]
pub extern "C" fn PyModule_AddIntConstant(
    module: *mut Object,
    name: *const c_char,
    value: c_long,
) -> c_int {
    add_attr(module, name, "PyModule_AddIntConstant", |vm| {
        Ok(vm.ctx.new_int(value).into())
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn PyModule_AddStringConstant(
    module: *mut Object,
    name: *const c_char,
    value: *const c_char,
) -> c_int {
    add_attr(module, name, "PyModule_AddStringConstant", |vm| {
        Ok(vm.ctx.new_str(text(value).unwrap_or_default()).into())
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn PyModule_AddType(module: *mut Object, ty: *mut Type) -> c_int {
    status(|vm| {
        let module = arg(vm, module)?;
        let class = arg(vm, ty.cast())?;
        let full = text(unsafe { (*ty).name }).unwrap_or("?");
        let name = full.rsplit('.').next().unwrap_or(full);
        module.set_attr(vm.ctx.intern_str(name), class, vm)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn PyModule_AddFunctions(module: *mut Object, methods: *mut MethodDef) -> c_int {
    status(|vm| add_methods(vm, &*arg(vm, module)?, module as usize, methods))
}

#[unsafe(no_mangle)]
pub extern "C" fn PyModule_GetDef(module: *mut Object) -> *mut ModuleDef {
    lookup_ptr(&DEFS, module as usize)
}

#[unsafe(no_mangle)]
pub extern "C" fn PyModule_GetName(module: *mut Object) -> *const c_char {
    guard(null(), |vm| {
        let name = arg(vm, module)?.get_attr("__name__", vm)?;
        Ok(unsafe { crate::api::PyUnicode_AsUTF8(borrowed(vm, &name)) })
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn PyModule_NewObject(name: *mut Object) -> *mut Object {
    object(|vm| {
        let name = arg(vm, name)?.str(vm)?;
        Ok(vm
            .new_module(&name.to_string_lossy(), vm.ctx.new_dict(), None)
            .into())
    })
}
