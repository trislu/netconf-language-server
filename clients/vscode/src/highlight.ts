// MIT License — see repository LICENSE.
//
// YANG-only colour palettes, applied as `editor.semanticTokenColorCustomizations`
// rules instead of by switching `workbench.colorTheme`.
//
// VS Code cannot language-scope that *setting*: its bracketed keys select a
// colour theme, and the setting is read at the theme layer. A rule *selector*,
// however, may carry a language id (`namespace:yang`), so each palette is
// written as ordinary user-setting rules whose keys all end in `:yang`. The UI
// theme, TextMate grammars and every other language stay untouched — a palette
// switch cannot flatten `*.tl`, Markdown or JSON the way a theme switch did.

import {
    ConfigurationTarget,
    QuickPickItem,
    window,
    workspace,
} from "vscode"

const SECTION = "netconf"
const PALETTE_SETTING = "highlightPalette"
const EDITOR_SECTION = "editor"
const RULES_SETTING = "semanticTokenColorCustomizations"

/// The language-id suffix every rule selector carries.
const SCOPE = ":yang"

/// A semantic token style as `editor.semanticTokenColorCustomizations`
/// accepts it.
interface Style {
    readonly foreground?: string
    readonly italic?: boolean
}

/// Palette keys are semantic token selectors *without* the language suffix, so
/// the table also records which standard type each colour targets. The values
/// mirror the built-in Light+ / Dark+ palettes, which is what the per-role
/// `netconf.semantic` classification is designed against.
const light: Readonly<Record<string, Style>> = {
    namespace: { foreground: "#267f99" },
    type: { foreground: "#267f99" },
    class: { foreground: "#267f99" },
    enum: { foreground: "#267f99" },
    interface: { foreground: "#267f99" },
    struct: { foreground: "#267f99" },
    typeParameter: { foreground: "#267f99" },
    parameter: { foreground: "#001080" },
    variable: { foreground: "#001080" },
    property: { foreground: "#001080" },
    enumMember: { foreground: "#0070c1" },
    event: { foreground: "#001080" },
    function: { foreground: "#795e26" },
    method: { foreground: "#795e26" },
    decorator: { foreground: "#795e26" },
    macro: { foreground: "#af00db" },
    keyword: { foreground: "#af00db" },
    modifier: { foreground: "#af00db" },
    comment: { foreground: "#008000", italic: true },
    string: { foreground: "#a31515" },
    number: { foreground: "#098658" },
    regexp: { foreground: "#811f3f" },
    operator: { foreground: "#000000" },
    label: { foreground: "#001080" },
    "keyword.boolean": { foreground: "#0000ff" },
}

const dark: Readonly<Record<string, Style>> = {
    namespace: { foreground: "#9cdcfe" },
    type: { foreground: "#4ec9b0" },
    class: { foreground: "#4ec9b0" },
    enum: { foreground: "#4ec9b0" },
    interface: { foreground: "#4ec9b0" },
    struct: { foreground: "#4ec9b0" },
    typeParameter: { foreground: "#4ec9b0" },
    parameter: { foreground: "#9cdcfe" },
    variable: { foreground: "#9cdcfe" },
    property: { foreground: "#9cdcfe" },
    enumMember: { foreground: "#4fc1ff" },
    event: { foreground: "#9cdcfe" },
    function: { foreground: "#dcdcaa" },
    method: { foreground: "#dcdcaa" },
    decorator: { foreground: "#dcdcaa" },
    macro: { foreground: "#c586c0" },
    keyword: { foreground: "#c586c0" },
    modifier: { foreground: "#c586c0" },
    comment: { foreground: "#6a9955", italic: true },
    string: { foreground: "#ce9178" },
    number: { foreground: "#b5cea8" },
    regexp: { foreground: "#d16969" },
    operator: { foreground: "#d4d4d4" },
    label: { foreground: "#9cdcfe" },
    "keyword.boolean": { foreground: "#569cd6" },
}

/// The shipped palettes, keyed by the `netconf.highlightPalette` value that
/// selects them. `"theme"` is absent on purpose: it means "write no rules".
const palettes: Readonly<Record<string, Readonly<Record<string, Style>>>> = {
    "netconf-light": light,
    "netconf-dark": dark,
}

/// Rule keys this extension owns, with their language suffix. Only these are
/// removed or rewritten, so a user's own `:yang` rules (for example
/// `*.deprecated:yang`) survive a palette switch.
const owned: ReadonlySet<string> = new Set(
    [...Object.keys(light), ...Object.keys(dark)].map((selector) => selector + SCOPE),
)

/// Write the selected palette into the user's semantic token rules.
///
/// `"theme"` (the default) removes the rules this extension wrote, returning
/// YANG to the active colour theme. Runs on activation and whenever
/// `netconf.highlightPalette` changes; other languages are never touched
/// because every key it writes ends in `:yang`.
export async function apply_highlight_palette(): Promise<void> {
    const selected = workspace.getConfiguration(SECTION).get<string>(PALETTE_SETTING) ?? "theme"
    const config = workspace.getConfiguration(EDITOR_SECTION)
    const inspected = config.inspect<Record<string, unknown>>(RULES_SETTING)
    const current: Record<string, unknown> = { ...(inspected?.globalValue ?? {}) }
    const rules: Record<string, unknown> = {
        ...(current.rules as Record<string, unknown> | undefined),
    }

    const wanted = new Map<string, Style>()
    for (const [selector, style] of Object.entries(palettes[selected] ?? {})) {
        wanted.set(selector + SCOPE, style)
    }

    let changed = false
    for (const key of owned) {
        const style = wanted.get(key)
        if (style === undefined) {
            if (key in rules) {
                delete rules[key]
                changed = true
            }
        } else if (JSON.stringify(rules[key]) !== JSON.stringify(style)) {
            rules[key] = style
            changed = true
        }
    }
    if (!changed) {
        return
    }

    if (Object.keys(rules).length > 0) {
        current.rules = rules
    } else {
        delete current.rules
    }
    const value = Object.keys(current).length > 0 ? current : undefined
    try {
        await config.update(RULES_SETTING, value, ConfigurationTarget.Global)
    } catch (err) {
        void window.showErrorMessage(`netconf: cannot update ${RULES_SETTING}: ${err}`)
    }
}

interface Choice extends QuickPickItem {
    readonly palette: string
}

/// Ask which palette to apply. The UI theme is never changed.
export async function choose_highlight_palette(): Promise<void> {
    const config = workspace.getConfiguration(SECTION)
    const active = config.get<string>(PALETTE_SETTING) ?? "theme"
    const choices: Choice[] = [
        {
            label: "Follow the colour theme",
            description: "no override; the active theme colours YANG",
            palette: "theme",
        },
        {
            label: "NETCONF Light",
            description: "YANG-only palette for light backgrounds",
            palette: "netconf-light",
        },
        {
            label: "NETCONF Dark",
            description: "YANG-only palette for dark backgrounds",
            palette: "netconf-dark",
        },
    ]
    for (const choice of choices) {
        choice.picked = choice.palette === active
    }
    const pick = await window.showQuickPick(choices, {
        title: "NETCONF: Highlight palette",
        placeHolder: "YANG colours only; the UI theme and other languages are unchanged",
    })
    if (pick === undefined) {
        return
    }
    await config.update(PALETTE_SETTING, pick.palette, ConfigurationTarget.Global)
    await apply_highlight_palette()
}
