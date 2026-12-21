(function (run) {
  'use strict';
  const define = Object.defineProperty;
  const entries = [];
  function defer(target, name) {
    const original = Object.getOwnPropertyDescriptor(target, name);
    entries.push({ target, name, original });
    define(target, name, {
      configurable: true,
      get() {
        load();
        return target[name];
      },
      set(value) {
        load();
        define(this, name, { value, writable: true, configurable: true });
      },
    });
  }
  function load() {
    if (!run) return;
    const init = run;
    run = null;
    for (let i = 0; i < entries.length; i++) {
      const { target, name, original } = entries[i];
      if (original) define(target, name, original);
      else delete target[name];
    }
    init(0);
    init(1);
  }
  defer(globalThis, 'Intl');
  defer(globalThis, 'Temporal');
  defer(Number.prototype, 'toLocaleString');
  defer(BigInt.prototype, 'toLocaleString');
  defer(Date.prototype, 'toLocaleString');
  defer(Date.prototype, 'toLocaleDateString');
  defer(Date.prototype, 'toLocaleTimeString');
  defer(Date.prototype, 'toTemporalInstant');
  defer(String.prototype, 'toLocaleLowerCase');
  defer(String.prototype, 'toLocaleUpperCase');
  defer(String.prototype, 'localeCompare');
})(globalThis.__zembedScript);
