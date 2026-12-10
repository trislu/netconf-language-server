-- Normalize a structural spelling into a selector (feature 005).
--
-- The vendor writes one level per segment, separated by " > ", and a keyword
-- step as `keyword#N` with a one-based count:
--
--     d:annotate "interfaces > interface > name > type#1"
--
-- Declared in `netconf.vendorExtensions` as:
--   { "module": "example-script-map", "extension": "annotate",
--     "script": "016_vendor_script_map/example-script-map.tl" }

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

-- One level: a name, or `keyword#N` where N counts from 1.
local function level_step(segment: string): any
    local head: any = string.match(segment, "^(.-)#%d+$")
    if head then
        local digits: any = string.match(segment, "#(%d+)$")
        return { keyword = head, index = tonumber(digits) - 1 }
    end
    return { name = segment }
end

local function normalize(ctx: Ctx): any
    local arg: any = ctx.statement.arg
    if type(arg) ~= "string" then
        return nil
    end
    local steps: {any} = {}
    local text: string = string.gsub(arg as string, "^/", "")
    for _, segment in ipairs(split(text, " > ")) do
        -- A segment may carry the module prefix, which the selector does not
        -- need: the walk stays in the scope module.
        local name: any = string.match(segment, ":(.*)$") or segment
        table.insert(steps, level_step(name))
    end
    if #steps == 0 then
        return nil
    end
    -- The map's scope is the module the annotated spellings live in.
    return { { scope = "if", steps = steps } }
end

return { version = 1, normalize = normalize }
