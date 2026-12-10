-- Normalize a one-based statement path into a selector (feature 004).
--
-- The vendor writes the path its own tooling uses: segments separated by "/",
-- every segment a statement name or a keyword with a one-based sibling index,
-- and the first segment "prefix:name" naming the module (scope) and its first
-- statement:
--
--     d:annotate "/if:interfaces/if:interface/name/type[1]"
--
-- Declared in `netconf.vendorExtensions` as:
--   { "module": "example-script-path", "extension": "annotate",
--     "script": "015_vendor_script_path/example-script-path.tl" }

local record Statement
    keyword: string
    arg: any
    range: any
    children: {Statement}
end

local record Ctx
    statement: Statement
    module: string
    slice: any
    resolve_abs: any
end

local function split(text: string, sep: string): {string}
    local parts: {string} = {}
    local start = 1
    while true do
        local at: any = string.find(text, sep, start, true)
        if not at then
            table.insert(parts, string.sub(text, start))
            return parts
        end
        table.insert(parts, string.sub(text, start, at - 1))
        start = at + #sep
    end
end

-- One segment: a name, or `keyword[N]` where N counts from 1.
local function segment_step(segment: string): any
    local head: any = string.match(segment, "^(.-)%[%d+%]$")
    if head then
        local digits: any = string.match(segment, "%[(%d+)%]$")
        return { keyword = head, index = tonumber(digits) - 1 }
    end
    return { name = segment }
end

local function normalize(ctx: Ctx): any
    local arg: any = ctx.statement.arg
    if type(arg) ~= "string" then
        return nil
    end
    local text: string = string.gsub(arg as string, "^/", "")
    local segments = split(text, "/")
    local first = table.remove(segments, 1) or ""
    local prefix: any = string.match(first, "^(.-):")
    if not prefix then
        return nil
    end
    local first_name: any = string.match(first, ":(.*)$") or first
    local steps: {any} = { { name = first_name } }
    for _, segment in ipairs(segments) do
        -- A segment may repeat the prefix, which the selector does not need.
        local name: any = string.match(segment, ":(.*)$") or segment
        table.insert(steps, segment_step(name))
    end
    return { { scope = prefix, steps = steps } }
end

return { version = 1, normalize = normalize }
