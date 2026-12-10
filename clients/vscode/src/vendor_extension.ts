// MIT License — see repository LICENSE.
//
// Command: declare a vendor extension (`netconf.vendorExtensions`).
//
// The declaration list is what the language server reads, but writing it by
// hand means knowing which field does what. This wizard asks for the four
// things a declaration needs and merges the item into the setting: the
// defining module, the extension's name, the argument form (a dropdown, the
// same options the setting contributes) and, for a statement map, its step
// symbols.

import { ConfigurationTarget, QuickPickItem, Uri, window, workspace } from "vscode"

type ArgumentForm = "schema-node-id" | "statement-path" | "statement-map"

type VendorExtensionItem = {
    module: string
    extension: string
    argument?: ArgumentForm
    steps?: string[]
    script?: string
}

/// The Teal a new script starts from: the records, the `normalize` signature
/// and the two target shapes a script can return.
const script_template = `-- Normalize a vendor spelling into a target (D33).
--
-- \`ctx.statement\` is the annotated extension statement: its \`keyword\`,
-- \`arg\`, \`range\` and \`children\`. Return a list of targets, or nil to
-- annotate nothing.
--
--   { scope = "if", steps = { { name = "interfaces" }, { keyword = "must", index = 0 } } }
--   { nodeid = "/if:interfaces/if:interface" }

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

local function normalize(ctx: Ctx): any
    local arg: any = ctx.statement.arg
    if type(arg) ~= "string" then
        return nil
    end
    -- TODO: turn \`arg\` into a selector (name or keyword + index steps) or a nodeid.
    return { { scope = "if", steps = { { name = "interfaces" } } } }
end

return { version = 1, normalize = normalize }
`

async function write_script(uri: Uri): Promise<void> {
    await workspace.fs.writeFile(uri, Buffer.from(script_template, "utf8"))
}

/// Create a Teal script from the template (`NETCONF: Create a Vendor Extension
/// Script`), defaulting to `plugins/vendor-extension.tl` under the folder.
export async function create_vendor_extension_script(): Promise<void> {
    const folder = workspace.workspaceFolders?.[0]?.uri
    const target = await window.showSaveDialog({
        saveLabel: "Create Teal script",
        filters: { Teal: ["tl"] },
        defaultUri: folder === undefined
            ? undefined
            : Uri.joinPath(folder, "plugins", "vendor-extension.tl"),
    })
    if (!target) {
        return
    }
    try {
        await write_script(target)
    } catch (err) {
        void window.showErrorMessage(`netconf: could not write the script: ${err}`)
        return
    }
    void window.showInformationMessage(
        `netconf: created ${workspace.asRelativePath(target)}; declare it in netconf.vendorExtensions`,
    )
}

const forms: Array<QuickPickItem & { value: ArgumentForm | "script" }> = [
    {
        label: "schema-node-id",
        description: "an absolute schema node, resolved against the compiled schema",
        value: "schema-node-id",
    },
    {
        label: "statement-path",
        description: "an absolute statement path, e.g. /if:interfaces/must[0]",
        value: "statement-path",
    },
    {
        label: "statement-map",
        description: "a module prefix plus named steps (declare the step symbols)",
        value: "statement-map",
    },
    {
        label: "script",
        description: "normalize the spelling in a Teal script",
        value: "script",
    },
]

const identifier = /^[A-Za-z_][A-Za-z0-9_.-]*$/
const symbol = /^[A-Za-z_][A-Za-z0-9_.-]*:[A-Za-z_][A-Za-z0-9_.-]*$/

// The declarations already in settings, whichever spelling is used there: the
// canonical list, or the `<module>:<extension>` map kept for compatibility.
function current_items(): VendorExtensionItem[] {
    const raw = workspace.getConfiguration("netconf").get<unknown>("vendorExtensions")
    if (Array.isArray(raw)) {
        return raw.filter(
            (entry): entry is VendorExtensionItem => !!entry && typeof entry === "object",
        )
    }
    if (raw && typeof raw === "object") {
        return Object.entries(
            raw as Record<string, { argument?: ArgumentForm; steps?: string[]; script?: string }>,
        ).map(([key, value]) => {
            const [module, extension] = key.split(":")
            return { module, extension, ...(value ?? {}) }
        })
    }
    return []
}

export async function declare_vendor_extension(): Promise<void> {
    const module = await window.showInputBox({
        title: "Vendor extension: defining module",
        prompt: "The module that defines the extension (a module name, not a prefix)",
        validateInput: (text) =>
            identifier.test(text.trim()) ? undefined : "Enter a module name",
    })
    if (!module) {
        return
    }
    const extension = await window.showInputBox({
        title: "Vendor extension: extension name",
        prompt: "The extension's name without a prefix, e.g. annotate",
        validateInput: (text) =>
            identifier.test(text.trim()) ? undefined : "Enter an extension name",
    })
    if (!extension) {
        return
    }
    const form = await window.showQuickPick(forms, {
        title: "Vendor extension: argument form",
        placeHolder: "Which target form is the extension's argument already?",
        matchOnDescription: true,
    })
    if (!form) {
        return
    }

    const item: VendorExtensionItem = {
        module: module.trim(),
        extension: extension.trim(),
    }
    if (form.value === "script") {
        const script = await window.showInputBox({
            title: "Vendor extension: Teal script",
            prompt: "Path to the Teal script, relative to the workspace root",
            value: `plugins/${item.module}-${item.extension}.tl`,
            validateInput: (text) =>
                text.trim().length > 0 ? undefined : "Enter a script path",
        })
        if (!script) {
            return
        }
        item.script = script.trim()
        // Offer to create the file when it is not there yet.
        const folder = workspace.workspaceFolders?.[0]?.uri
        if (folder !== undefined) {
            const uri = Uri.joinPath(folder, item.script)
            const exists = await workspace.fs.stat(uri).then(
                () => true,
                () => false,
            )
            if (!exists) {
                const choice = await window.showInformationMessage(
                    `${item.script} does not exist yet. Create it from the template?`,
                    "Create",
                    "Skip",
                )
                if (choice === "Create") {
                    await write_script(uri)
                }
            }
        }
    } else {
        item.argument = form.value
    }
    if (form.value === "statement-map") {
        const steps = await window.showInputBox({
            title: "Vendor extension: step symbols",
            prompt: "The <module>:<extension> symbols that introduce a step, comma separated",
            placeHolder: "bob-ext:annotate-stmt",
            validateInput: (text) => {
                const parts = text
                    .split(",")
                    .map((part) => part.trim())
                    .filter(Boolean)
                if (parts.length === 0) {
                    return "Declare at least one step symbol"
                }
                return parts.every((part) => symbol.test(part))
                    ? undefined
                    : "Each step is <module>:<extension>"
            },
        })
        if (!steps) {
            return
        }
        item.steps = steps
            .split(",")
            .map((part) => part.trim())
            .filter(Boolean)
    }

    // Replace a previous declaration for the same extension instead of adding a
    // second one the language server would never reach.
    const existing = current_items()
    const replaced = existing.some(
        (entry) => entry.module === item.module && entry.extension === item.extension,
    )
    const next = [
        ...existing.filter(
            (entry) => !(entry.module === item.module && entry.extension === item.extension),
        ),
        item,
    ]
    // A folder-scoped window writes `.vscode/settings.json`; a window with no
    // folder has no workspace scope, so the declaration goes into user settings.
    const target = workspace.workspaceFolders?.length
        ? ConfigurationTarget.Workspace
        : ConfigurationTarget.Global
    try {
        await workspace.getConfiguration("netconf").update("vendorExtensions", next, target)
    } catch (err) {
        void window.showErrorMessage(`netconf: could not update vendorExtensions: ${err}`)
        return
    }
    const where = target === ConfigurationTarget.Workspace ? "workspace settings" : "user settings"
    void window.showInformationMessage(
        `netconf: ${item.module}:${item.extension} declared as ${item.argument} in ${where}` +
            (replaced ? " (replacing the previous declaration)" : ""),
    )
}
