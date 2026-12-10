//! Switch between the two shipped colour themes (NETCONF Light and NETCONF
//! Dark) without disturbing the per-role `netconf.semantic` classification.
//!
//! VS Code does not allow `editor.semanticTokenColorCustomizations` to be
//! scoped to one language (`editor.semanticTokenColors` is a theme-file key,
//! not a setting), so the palettes ship as real colour themes in `themes/` and
//! the command selects one through `workbench.colorTheme`. The themes colour
//! every standard semantic token type, so a role mapped by `netconf.semantic`
//! to any type still gets a colour.

import {
    ConfigurationTarget,
    ExtensionContext,
    QuickPickItem,
    window,
    workspace,
} from "vscode"

/// The command's choices: the two themes, and going back to what was active
/// before the first switch.
interface Choice extends QuickPickItem {
    readonly theme?: string
}

const previous_theme_key = "netconf.highlight.previousTheme"

/// Ask which NETCONF theme to activate, or restore the previous UI theme.
export async function choose_highlight_theme(
    context: ExtensionContext,
): Promise<void> {
    const config = workspace.getConfiguration("workbench")
    const active = config.get<string>("colorTheme") ?? ""
    const previous = context.globalState.get<string>(previous_theme_key)
    const choices: Choice[] = [
        {
            label: "NETCONF Light",
            description: "light palette for YANG semantic tokens",
            theme: "NETCONF Light",
        },
        {
            label: "NETCONF Dark",
            description: "dark palette for YANG semantic tokens",
            theme: "NETCONF Dark",
        },
    ]
    if (previous !== undefined && previous !== active) {
        choices.push({
            label: `Restore ${previous}`,
            description: "the theme that was active before",
            theme: previous,
        })
    }
    const pick = await window.showQuickPick(choices, {
        title: "NETCONF: Highlight theme",
        placeHolder: `Current theme: ${active || "default"}`,
    })
    if (pick?.theme === undefined) {
        return
    }
    // Remember the theme that was active before the first NETCONF switch.
    if (previous === undefined || previous === active) {
        await context.globalState.update(previous_theme_key, active)
    }
    await config.update("colorTheme", pick.theme, ConfigurationTarget.Global)
    void window.showInformationMessage(
        `netconf: colour theme switched to ${pick.label}`,
    )
}
