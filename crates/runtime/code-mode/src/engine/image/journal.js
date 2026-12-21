function journal(values, emit, OriginalDate, random, performance, base) {
    let next = 0
    let floor = 0
    const origin = performance.now()
    const read = (kind, live) => {
        const value = next < values.length ? values[next++] : live()
        emit(kind + String(value))
        return value
    }
    const now = () => read('D', OriginalDate.now)
    function JournaledDate(...args) {
        if (!new.target) return new OriginalDate(now()).toString()
        return Reflect.construct(OriginalDate, args.length ? args : [now()], new.target)
    }
    JournaledDate.prototype = OriginalDate.prototype
    JournaledDate.prototype.constructor = JournaledDate
    JournaledDate.now = now
    Object.setPrototypeOf(JournaledDate, OriginalDate)
    globalThis.Date = JournaledDate
    Math.random = () => read('R', random)
    globalThis.performance.now = () => {
        floor = read('P', () => Math.max(floor, base + performance.now() - origin))
        return floor
    }
}
