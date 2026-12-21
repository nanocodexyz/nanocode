# Code Mode

`engine::EmbeddedHost` runs JavaScript and TypeScript cells on native and Wasm hosts.
The build uses Zig 0.17.1 to compile Nanocode's tool, content and journal helpers
into a custom Zembed 0.34.0 image.

Native builds and Wasm with `local-cells-builtins` include the Node and Web APIs.
Wasm with `local-cells` alone adds only console and UTF-8 helpers to the base image.

`start_cell` starts a fresh context with tool definitions and stored JSON values.
`read_event` yields tool calls, content, notifications, explicit yields, completion
or script failure. `send_tool_result` resolves or rejects a nested tool call.

Each active cell keeps its Zembed `Sandbox` alive across pauses and tool calls.
The sandbox caps the guest heap at 64 MiB and fuel at 10 billion units.
Nanocode can lower both limits. On Wasm it supplies the clock and random source.

Nanocode replays recorded tool results, timers, clock readings, random numbers
and bytes from the cell journal in order. Guest text stays separate from journal entries,
including text in MCP content blocks and generated image hints.

The Node library grants no network or host filesystem access by default.
`with_workspace` serves Node filesystem calls from a Zembed storage backend
(`backend::Backend`) at one virtual root. `backend::Stat` can supply permission
bits and a modification time for each path.

With the Node library, a prelude can call `callSync('ws', request)` under the same root.
The first access to Intl, Temporal or a locale method in each cell loads the
locale scripts. They use the cell's heap and fuel and supply a subset of CLDR
locales. The image also supports guest WebAssembly and single-agent Atomics.

`host.grant_bytes(bytes::put(data))` grants the next cell one external buffer.
Transfers go through a synchronous zembed tool.
Pass the ID to the script to read it with `__nanocodeBytes.take(id)` or
`__nanocodeBytes.text(id)`. A second read fails. For the reverse direction,
return the ID from `__nanocodeBytes.put(buffer)` and call `bytes::take(id)` in Rust.
