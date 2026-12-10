# Vendored Teal compiler

`tl.lua` is the Teal compiler (Teal 0.24.8, tag `v0.24.8` of
<https://github.com/teal-language/tl>), the same source as the LuaRocks rock
`tl-0.24.8-1.src.rock`. It is MIT-licensed; `LICENSE` is the upstream license
file.

The server embeds this file with `include_str!` and runs it in a trusted Lua
state to compile a vendor script from Teal to Lua; the generated Lua then runs
in the sandboxed state (D33). Nothing is downloaded at build or run time.
