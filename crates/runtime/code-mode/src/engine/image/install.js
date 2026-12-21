const { stringify, normalizeImage, normalizeAudio, generatedImageItems } = createValueHelpers()
let definitions, emit
function install(g) {
    g.copy = copy
    g.toolSchema = name => {
        if (typeof name !== 'string' || !name) throw 'toolSchema expects a non-empty tool name'
        const tool = definitions.find(t => t.name === name || t.tool_name === name)
        if (!tool) return undefined
        return JSON.parse(JSON.stringify({inputSchema: tool.input_schema ?? null, outputSchema: tool.output_schema ?? null}))
    }
    const content = item => emit('C' + JSON.stringify(item))
    const audio = value => content(normalizeAudio(value))
    const generatedImage = value => generatedImageItems(value).forEach(content)
    let pending
    const show = (item, detail) => {
        const path = typeof item === 'string' ? item : item?.path ?? item?.image_url
        if (typeof path === 'string' && path && !item?.file_id && !/^[a-z][\w+.-]*:/i.test(path)) {
            const reader = definitions.find(tool => tool.image_reader)
            if (reader) {
                const effective = detail ?? item.detail
                const args = { [reader.image_reader]: path }
                const hint = typeof effective === 'string' ? effective.toLowerCase() : undefined
                const viewImage = (reader.tool_name ?? reader.name) === 'view_image'
                if (viewImage && (hint === 'high' || hint === 'original')) args.detail = hint
                const result = g.tools[reader.name](args)
                pending = Promise.all([pending, result]).then(([, response]) => {
                    const images = response.content ?? response
                    for (const value of Array.isArray(images) ? images : [images]) {
                        content(normalizeImage(value, effective))
                    }
                })
                return
            }
        }
        content(normalizeImage(item, detail))
    }
    const image = (value, detail) => {
        const items = value?.content ?? value
        if (!Array.isArray(items)) return show(items, detail)
        if (!items.length) throw 'image expects at least one image item in an array'
        for (const item of items.flat(Infinity)) show(item, detail)
    }
    const text = value => emit('T' + stringify(value))
    const notify = value => {
        const message = stringify(value)
        if (!message.trim()) throw 'notify expects non-empty text'
        emit('N' + message)
    }
    const block = item => {
        if (item?.type === 'text' && typeof item.text === 'string') return text(item.text)
        if (item?.type === 'image') return image(item)
        if (item?.type === 'audio') return audio(item)
        throw new TypeError('content expects one MCP ContentBlock')
    }
    const blocks = value => {
        if (typeof value === 'string' || typeof value?.[Symbol.iterator] !== 'function') return block(value)
        for (const item of value) block(item)
    }
    return {
        globals: { audio, console: g.console, content: blocks, generatedImage, image, notify, text },
        images: () => pending,
    }
}
