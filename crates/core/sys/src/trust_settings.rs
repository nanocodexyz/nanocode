use crate::{core_foundation::Object, libc};
use std::{
    ffi::{CStr, c_void},
    fmt, mem,
    num::NonZeroI32,
    ptr::{self, NonNull},
    sync::OnceLock,
};

type OsStatus = i32;
type Reference = *const c_void;
type CopyCertificates = unsafe extern "C" fn(u32, *mut Reference) -> OsStatus;
type CopyTrustSettings = unsafe extern "C" fn(Reference, u32, *mut Reference) -> OsStatus;
type CopyData = unsafe extern "C" fn(Reference) -> Reference;
type CopyErrorMessage = unsafe extern "C" fn(OsStatus, *mut c_void) -> Reference;

const SECURITY_PATH: &CStr = c"/System/Library/Frameworks/Security.framework/Security";
const STATUS_SUCCESS: OsStatus = 0;
const STATUS_NO_TRUST_SETTINGS: OsStatus = -25263;
const RESULT_TRUST_ROOT: i64 = 1;
const RESULT_TRUST_AS_ROOT: i64 = 2;
const RESULT_DENY: i64 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Domain {
    User,
    Admin,
    System,
}

impl Domain {
    const fn value(self) -> u32 {
        match self {
            Self::User => 0,
            Self::Admin => 1,
            Self::System => 2,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrustSetting {
    TrustRoot,
    TrustAsRoot,
    Deny,
}

#[derive(Debug)]
pub struct Certificate {
    pub der: Vec<u8>,
    pub trust: Result<Option<TrustSetting>, Status>,
}

#[derive(Clone)]
pub struct Status {
    code: NonZeroI32,
    message: Option<String>,
}

impl Status {
    pub const fn code(&self) -> i32 {
        self.code.get()
    }

    pub fn message(&self) -> Option<&str> {
        self.message.as_deref()
    }
}

impl fmt::Debug for Status {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut builder = formatter.debug_struct("Error");
        builder.field("code", &self.code);
        if let Some(message) = &self.message {
            builder.field("message", message);
        }
        builder.finish()
    }
}

impl fmt::Display for Status {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.message {
            Some(message) => formatter.write_str(message),
            None => write!(formatter, "error code {}", self.code),
        }
    }
}

impl std::error::Error for Status {}

#[derive(Clone, Debug)]
pub struct LibraryError {
    name: &'static CStr,
    message: Option<String>,
}

impl fmt::Display for LibraryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = self.name.to_string_lossy();
        match &self.message {
            Some(message) => write!(formatter, "loading {name}: {message}"),
            None => write!(formatter, "loading {name} failed"),
        }
    }
}

impl std::error::Error for LibraryError {}

#[derive(Clone)]
pub enum TrustSettingsError {
    Status(Status),
    Library(LibraryError),
}

impl fmt::Debug for TrustSettingsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Status(status) => fmt::Debug::fmt(status, formatter),
            Self::Library(error) => fmt::Debug::fmt(error, formatter),
        }
    }
}

impl fmt::Display for TrustSettingsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Status(status) => fmt::Display::fmt(status, formatter),
            Self::Library(error) => fmt::Display::fmt(error, formatter),
        }
    }
}

impl std::error::Error for TrustSettingsError {}

pub fn certificates(domain: Domain) -> Result<Vec<Certificate>, TrustSettingsError> {
    let library = LIBRARY
        .get_or_init(Library::load)
        .as_ref()
        .map_err(|error| TrustSettingsError::Library(error.clone()))?;
    let Some(array) = library
        .copy_certificates(domain)
        .map_err(TrustSettingsError::Status)?
    else {
        return Ok(Vec::new());
    };
    let policy_name = Object::static_string("kSecTrustSettingsPolicyName");
    let ssl_server = Object::static_string("sslServer");
    let result_key = Object::static_string("kSecTrustSettingsResult");
    Ok(array
        .array_values(usize::MAX)
        .into_iter()
        .map(|certificate| Certificate {
            der: library.certificate_der(&certificate),
            trust: library.trust_setting(
                &certificate,
                domain,
                &policy_name,
                &ssl_server,
                &result_key,
            ),
        })
        .collect())
}

struct Library {
    copy_certificates: CopyCertificates,
    copy_trust_settings: CopyTrustSettings,
    copy_data: CopyData,
    copy_error_message: CopyErrorMessage,
}

static LIBRARY: OnceLock<Result<Library, LibraryError>> = OnceLock::new();

fn dynamic_error() -> Option<String> {
    let message = unsafe { libc::dlerror() };
    (!message.is_null()).then(|| {
        unsafe { CStr::from_ptr(message) }
            .to_string_lossy()
            .into_owned()
    })
}

fn resolve(handle: NonNull<c_void>, name: &'static CStr) -> Result<*mut c_void, LibraryError> {
    let address = unsafe { libc::dlsym(handle.as_ptr(), name.as_ptr()) };
    if address.is_null() {
        return Err(LibraryError {
            name,
            message: dynamic_error(),
        });
    }
    Ok(address)
}

impl Library {
    fn load() -> Result<Self, LibraryError> {
        let handle =
            unsafe { libc::dlopen(SECURITY_PATH.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL) };
        let security = NonNull::new(handle).ok_or_else(|| LibraryError {
            name: SECURITY_PATH,
            message: dynamic_error(),
        })?;
        let copy_certificates = resolve(security, c"SecTrustSettingsCopyCertificates")?;
        let copy_trust_settings = resolve(security, c"SecTrustSettingsCopyTrustSettings")?;
        let copy_data = resolve(security, c"SecCertificateCopyData")?;
        let copy_error_message = resolve(security, c"SecCopyErrorMessageString")?;
        Ok(unsafe {
            Self {
                copy_certificates: mem::transmute::<*mut c_void, CopyCertificates>(
                    copy_certificates,
                ),
                copy_trust_settings: mem::transmute::<*mut c_void, CopyTrustSettings>(
                    copy_trust_settings,
                ),
                copy_data: mem::transmute::<*mut c_void, CopyData>(copy_data),
                copy_error_message: mem::transmute::<*mut c_void, CopyErrorMessage>(
                    copy_error_message,
                ),
            }
        })
    }

    fn status(&self, code: OsStatus) -> Status {
        let code = NonZeroI32::new(code).expect("a failing OSStatus is not errSecSuccess");
        let message = unsafe {
            Object::from_create_rule((self.copy_error_message)(code.get(), ptr::null_mut()))
        }
        .and_then(|object| object.text());
        Status { code, message }
    }

    fn copy_certificates(&self, domain: Domain) -> Result<Option<Object>, Status> {
        let mut array: Reference = ptr::null();
        match unsafe { (self.copy_certificates)(domain.value(), &mut array) } {
            STATUS_NO_TRUST_SETTINGS => Ok(None),
            STATUS_SUCCESS => {
                let array = unsafe { Object::from_create_rule(array) };
                assert!(
                    array.is_some(),
                    "SecTrustSettingsCopyCertificates succeeded without an array"
                );
                Ok(array)
            }
            failed => Err(self.status(failed)),
        }
    }

    fn certificate_der(&self, certificate: &Object) -> Vec<u8> {
        let data = unsafe { Object::from_create_rule((self.copy_data)(certificate.as_ptr())) }
            .expect("SecCertificateCopyData returns the certificate's data");
        data.data_bytes()
    }

    fn trust_setting(
        &self,
        certificate: &Object,
        domain: Domain,
        policy_name: &Object,
        ssl_server: &Object,
        result_key: &Object,
    ) -> Result<Option<TrustSetting>, Status> {
        let mut array: Reference = ptr::null();
        let status =
            unsafe { (self.copy_trust_settings)(certificate.as_ptr(), domain.value(), &mut array) };
        if status != STATUS_SUCCESS {
            return Err(self.status(status));
        }
        let settings = unsafe { Object::from_create_rule(array) }
            .expect("SecTrustSettingsCopyTrustSettings succeeded without an array");
        for setting in settings.array_values(usize::MAX) {
            assert!(setting.is_dictionary(), "a trust setting is a CFDictionary");
            if let Some(name) = setting.dictionary_find(policy_name)
                && &name != ssl_server
            {
                continue;
            }
            let result = setting
                .dictionary_find(result_key)
                .and_then(|number| {
                    assert!(number.is_number(), "kSecTrustSettingsResult is a CFNumber");
                    number.integer()
                })
                .unwrap_or(RESULT_TRUST_ROOT);
            match result {
                RESULT_TRUST_ROOT => return Ok(Some(TrustSetting::TrustRoot)),
                RESULT_TRUST_AS_ROOT => return Ok(Some(TrustSetting::TrustAsRoot)),
                RESULT_DENY => return Ok(Some(TrustSetting::Deny)),
                _ => continue,
            }
        }
        Ok(None)
    }
}
