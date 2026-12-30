use std::fmt::Write as _;
use std::path::Path;

use tower_lsp::lsp_types::{
    Hover, HoverContents, MarkupContent, MarkupKind, Position as LspPosition,
};

use rotom::compiler::{
    ast::{ExpressionKind, ScriptFile, Statement, StatementKind},
    sourcemap::{Position as SourcePosition, SourceMap},
};
use rotom::database::{Command, ConstantDb, DatabaseV2};

use crate::message_refs::{find_command_at_offset, is_text_slot, resolve_archive_id};
use crate::util::parse_source;

/// Produces an LSP hover response for the symbol at `position` in `source`.
///
/// Uses `project` and `source_path` for context when provided.
/// Returns `None` if no hover information is available.
pub fn compute_hover(
    source: &str,
    position: LspPosition,
    project: Option<&rotom::ProjectContext>,
    source_path: Option<&Path>,
) -> Option<Hover> {
    let map = SourceMap::new(source);
    let byte_offset = map.position_to_byte(SourcePosition {
        line: position.line,
        character: position.character,
    });

    // Look everything up from the start of the word: spans exclude their end, but
    // editors report the right half of the last character as the position after it.
    let (byte_offset, word) = extract_word(source, byte_offset)?;

    // Parse the source once — shared by alias lookup and message text resolution.
    let ast = parse_source(source);

    if let (Some(ast), Some(project)) = (ast.as_ref(), project)
        && let Some((command, args, 0)) = find_command_at_offset(&ast.items, byte_offset)
        && project.db().is_global_script_call(command)
        && let Some(ExpressionKind::ModuleRef { module, label }) = args.first().map(|arg| &arg.node)
        && let Ok(resolved) = project.resolve_global_script_ref(module, label)
    {
        return Some(Hover {
            contents: HoverContents::Markup(MarkupContent {
                kind: MarkupKind::Markdown,
                value: format!(
                    "**{module}::{label}**\n\nGlobal script ID: `{}`\n\nCanonical module: `{}`\n\nFile: `{}`, script `#{}`",
                    resolved.script_id,
                    resolved.module,
                    resolved.script_file_id,
                    resolved.symbol.slot,
                ),
            }),
            range: None,
        });
    }

    let workspace = project.and_then(|project| project.workspace());
    let db = project.map(rotom::ProjectContext::db);
    let mut file_constants = None;
    if let (Some(project), Some(ast), Some(script_dir)) =
        (project, ast.as_ref(), source_path.and_then(Path::parent))
        && (source.contains("#include") || source.contains("#define"))
    {
        let mut constants = project.project_constants().clone();
        let _ = constants.apply_directives(script_dir, source, &ast.items);
        file_constants = Some(constants);
    }
    let constants = file_constants
        .as_ref()
        .or_else(|| project.map(rotom::ProjectContext::project_constants));
    let script_file_name = project
        .and_then(rotom::ProjectContext::workspace)
        .zip(source_path)
        .and_then(|(workspace, path)| workspace.script_name(path));
    let script_file_name = script_file_name.as_deref();

    // `Menu` is also a legacy database command name. Call-style `Menu(...)`
    // is always the builder syntax and must win that name collision.
    if matches!(word.as_str(), "Menu" | "MenuGlobal")
        && source
            .get(byte_offset + word.len()..)
            .is_some_and(|rest| rest.trim_start().starts_with('('))
    {
        return Some(Hover {
            contents: HoverContents::Markup(MarkupContent {
                kind: MarkupKind::Markdown,
                value: builtin_hover(&word)?,
            }),
            range: None,
        });
    }

    // Try commands first.
    if let Some(db) = db {
        if let Ok(cmd) = db.get_command(&word) {
            return Some(Hover {
                contents: HoverContents::Markup(MarkupContent {
                    kind: MarkupKind::Markdown,
                    value: format_command_hover(&word, cmd),
                }),
                range: None,
            });
        }

        // Check legacy names, show the canonical name prominently.
        for (canonical, cmd) in &db.commands {
            if cmd.legacy_name.as_deref() == Some(&word) && canonical != &word {
                let mut lines = Vec::new();
                lines.push(format!("**{canonical}**"));
                lines.push(String::new());
                lines.push(format!("Also known as `{word}` (legacy alias)"));

                if let Some(desc) = &cmd.description {
                    lines.push(String::new());
                    lines.push(desc.clone());
                }

                if !cmd.params.is_empty() {
                    lines.push(String::new());
                    lines.push("**Parameters:**".to_string());
                    for p in &cmd.params {
                        lines.push(format_param_desc(p));
                    }
                }

                return Some(Hover {
                    contents: HoverContents::Markup(MarkupContent {
                        kind: MarkupKind::Markdown,
                        value: lines.join("\n"),
                    }),
                    range: None,
                });
            }
        }
    }

    // Built-in language keywords.
    let builtin_word = word.strip_prefix('.').unwrap_or(&word);
    if let Some(hover) = builtin_hover(builtin_word) {
        return Some(Hover {
            contents: HoverContents::Markup(MarkupContent {
                kind: MarkupKind::Markdown,
                value: hover,
            }),
            range: None,
        });
    }

    // Try constants (may be augmented with message text below).
    let constant_value = constants.and_then(|constants| constants.get(&word));
    if let Some(value) = constant_value {
        let mut content = format!("**{word}**\n\nConstant value: `{value}` hex: `0x{value:x}`");
        append_global_script_info(&mut content, byte_offset, value, ast.as_ref(), project);
        append_message_text(
            &mut content,
            byte_offset,
            value,
            ast.as_ref(),
            workspace,
            script_file_name,
            db,
            constants,
        );
        return Some(Hover {
            contents: HoverContents::Markup(MarkupContent {
                kind: MarkupKind::Markdown,
                value: content,
            }),
            range: None,
        });
    }

    // Try aliases defined in the source file.
    if let Some(ref ast) = ast
        && let Some((alias_value, alias_name)) = find_alias_in_items(&ast.items, &word)
    {
        let value_str = match &alias_value.node {
            ExpressionKind::Number(n) => format!("{n}"),
            ExpressionKind::Identifier(id) => id.clone(),
            ExpressionKind::String(segs) => segs
                .iter()
                .map(|(s, _)| s.as_str())
                .collect::<Vec<_>>()
                .join(" "),
            ExpressionKind::Label(l) => format!(".{l}"),
            ExpressionKind::ModuleRef { module, label } => format!("{module}::{label}"),
            ExpressionKind::Prefix { operator, id } => {
                format!("{operator:?} {}", format_expr(id))
            }
            ExpressionKind::Infix {
                left,
                operator,
                right,
            } => {
                format!("{} {operator:?} {}", format_expr(left), format_expr(right))
            }
            ExpressionKind::Call { .. } => format_expr(&alias_value),
            ExpressionKind::InlineAction { .. } => "action(...)".to_string(),
            ExpressionKind::Error => "<error>".to_string(),
        };
        let value_int: i32 = value_str.parse().ok()?;
        let mut content =
            format!("**{alias_name}**\n\nAlias value: `{value_str}` hex: `0x{value_int:x}`");
        append_message_text(
            &mut content,
            byte_offset,
            value_int,
            Some(ast),
            workspace,
            script_file_name,
            db,
            constants,
        );
        return Some(Hover {
            contents: HoverContents::Markup(MarkupContent {
                kind: MarkupKind::Markdown,
                value: content,
            }),
            range: None,
        });
    }

    // Raw number literal — show hex/decimal conversion.
    // Optionally augmented with message text when inside a text_slot command.
    if let Ok(num) = word
        .strip_prefix("0x")
        .or_else(|| word.strip_prefix("0X"))
        .map_or_else(|| word.parse::<i32>(), |hex| i32::from_str_radix(hex, 16))
    {
        let mut content = if word.starts_with("0x") || word.starts_with("0X") {
            format!("**{word}**\n\nDecimal: `{num}`")
        } else {
            format!("**{word}**\n\nHex: `0x{num:x}`")
        };
        append_global_script_info(&mut content, byte_offset, num, ast.as_ref(), project);
        append_message_text(
            &mut content,
            byte_offset,
            num,
            ast.as_ref(),
            workspace,
            script_file_name,
            db,
            constants,
        );
        return Some(Hover {
            contents: HoverContents::Markup(MarkupContent {
                kind: MarkupKind::Markdown,
                value: content,
            }),
            range: None,
        });
    }

    None
}

/// If the cursor is on a global-script-call argument (`CallCommonScript` et
/// al.), append the resolved range/file/script-number from the workspace's
/// global script table.
fn append_global_script_info(
    content: &mut String,
    byte_offset: usize,
    script_id: i32,
    ast: Option<&ScriptFile>,
    project: Option<&rotom::ProjectContext>,
) {
    let Some(ast) = ast else { return };
    let Some(project) = project else { return };
    let Some(workspace) = project.workspace() else {
        return;
    };
    let Some((command, _args, _arg_index)) = find_command_at_offset(&ast.items, byte_offset) else {
        return;
    };
    if !project.db().is_global_script_call(command) {
        return;
    }
    let Some(id_u16) = u16::try_from(script_id).ok() else {
        return;
    };
    let Some(entry) = workspace.global_script_table.lookup(id_u16) else {
        return;
    };
    let script_number = id_u16 - entry.min_script_id + 1;
    let _ = write!(
        content,
        "\n\nGlobal script: **{}** → file `{}`, script `#{script_number}`",
        entry.range.display_name(),
        entry.script_file_id,
    );
}

/// Appends archive message text to `content` when the cursor is on a text slot.
///
/// Finds the text from the source position, message index, and project data.
/// Keeps control markers visible, with line breaks after `\n` and `\f`
/// and a blank line after `\r`.
#[allow(clippy::too_many_arguments)]
fn append_message_text(
    content: &mut String,
    byte_offset: usize,
    msg_index: i32,
    ast: Option<&ScriptFile>,
    workspace: Option<&uxie::Workspace>,
    script_file_name: Option<&str>,
    db: Option<&DatabaseV2>,
    constants: Option<&ConstantDb>,
) {
    let Some(ast) = ast else { return };
    let Some(workspace) = workspace else { return };
    let Some(text) = resolve_message_text(
        byte_offset,
        msg_index,
        ast,
        workspace,
        script_file_name,
        db,
        constants,
    ) else {
        return;
    };
    // An explicit text language prevents editors from highlighting dialogue as
    // source code. The fence must be longer than any backtick run in the text.
    let longest_run = text.split(|ch| ch != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(3.max(longest_run + 1));
    let _ = write!(content, "\n\n> {fence}text\n> «");
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\n' {
            content.push_str("\n> ");
            continue;
        }
        content.push(ch);
        if ch == '\\' && chars.peek().is_some_and(|c| matches!(c, 'n' | 'r' | 'f')) {
            let control = chars.next().unwrap();
            content.push(control);
            if chars.peek().is_some() {
                if control == 'r' {
                    content.push_str("\n>");
                }
                content.push_str("\n> ");
            }
        }
    }
    let _ = write!(content, "»\n> {fence}");
}

/// Determine the archive ID and fetch the message text for the hovered
/// argument, or return `None` if this position does not correspond to a
/// message index.
fn resolve_message_text(
    byte_offset: usize,
    msg_index: i32,
    ast: &ScriptFile,
    workspace: &uxie::Workspace,
    script_file_name: Option<&str>,
    db: Option<&DatabaseV2>,
    constants: Option<&ConstantDb>,
) -> Option<String> {
    let (command, args, arg_index) = find_command_at_offset(&ast.items, byte_offset)?;

    // Guard: cursor must be on a text slot parameter.
    if !is_text_slot(command, arg_index, db) {
        return None;
    }

    let archive_id = resolve_archive_id(
        command,
        args,
        &ast.items,
        byte_offset,
        workspace,
        script_file_name,
        constants,
    )?;

    workspace.read_message(archive_id, msg_index as u16)
}

/// Returns `expr` as hover text. Does not change the expression.
fn format_expr(expr: &rotom::compiler::ast::Expression) -> String {
    match &expr.node {
        ExpressionKind::Number(n) => n.to_string(),
        ExpressionKind::Identifier(id) => id.clone(),
        ExpressionKind::String(segs) => segs
            .iter()
            .map(|(s, _)| s.as_str())
            .collect::<Vec<_>>()
            .join(" "),
        ExpressionKind::Label(l) => format!(".{l}"),
        ExpressionKind::ModuleRef { module, label } => format!("{module}::{label}"),
        ExpressionKind::Prefix { operator, id } => format!("{operator:?} {}", format_expr(id)),
        ExpressionKind::Infix {
            left,
            operator,
            right,
        } => {
            format!("{} {operator:?} {}", format_expr(left), format_expr(right))
        }
        ExpressionKind::Call {
            function,
            args,
            destination,
        } => {
            let arg_strs: Vec<String> = args.iter().map(format_expr).collect();
            let mut call = format!("{}({})", format_expr(function), arg_strs.join(", "));
            if let Some(destination) = destination {
                write!(call, ".into({})", format_expr(destination)).unwrap();
            }
            call
        }
        ExpressionKind::InlineAction { .. } => "action(...)".to_string(),
        ExpressionKind::Error => "<error>".to_string(),
    }
}

fn find_alias_in_items(
    items: &[Statement],
    word: &str,
) -> Option<(rotom::compiler::ast::Expression, String)> {
    for item in items {
        if let StatementKind::AliasStatement { value, name } = &item.node
            && name == word
        {
            return Some((value.clone(), name.clone()));
        }
        // Recurse into blocks.
        let body = match &item.node {
            StatementKind::Function { body, .. }
            | StatementKind::Action { body, .. }
            | StatementKind::IfStatement { body, .. }
            | StatementKind::WhileStatement { body, .. } => Some(body),
            _ => None,
        };
        if let Some(body) = body
            && let Some(result) = find_alias_in_items(body, word)
        {
            return Some(result);
        }
        if let StatementKind::IfStatement { elseblock, .. } = &item.node
            && let Some(elsebody) = elseblock
            && let Some(result) = find_alias_in_items(elsebody, word)
        {
            return Some(result);
        }
        if let StatementKind::MatchStatement { cases, default, .. } = &item.node {
            for case in cases {
                if let Some(result) = find_alias_in_items(&case.body, word) {
                    return Some(result);
                }
            }
            if let Some(default) = default
                && let Some(result) = find_alias_in_items(default, word)
            {
                return Some(result);
            }
        }
    }
    None
}

fn format_command_hover(name: &str, cmd: &Command) -> String {
    let mut lines = Vec::new();
    lines.push(format!("# {name}"));

    let type_label = match cmd.cmd_type {
        rotom::database::CommandType::Macro => "(macro)".to_string(),
        rotom::database::CommandType::Movement => match cmd.id {
            Some(id) => format!("(movement id: {id})"),
            None => "(movement)".to_string(),
        },
        rotom::database::CommandType::ScriptCmd => match cmd.id {
            Some(id) => format!("(command id: {id:#04x})"),
            None => "(command)".to_string(),
        },
        rotom::database::CommandType::LevelscriptCmd => "(levelscript command)".to_string(),
    };
    lines.push(type_label);

    if let Some(legacy) = &cmd.legacy_name
        && name != legacy
    {
        lines.push(String::new());
        lines.push(format!("legacy name: `{legacy}`"));
    }

    if let Some(desc) = &cmd.description {
        lines.push(String::new());
        lines.push(desc.clone());
    }

    if !cmd.params.is_empty() {
        lines.push(String::new());
        lines.push("## Parameters:".to_string());
        for p in &cmd.params {
            lines.push(format_param_desc(p));
        }
    }

    if let Some(expansion) = &cmd.expansion {
        lines.push(String::new());
        lines.push("## Expansion:".to_string());
        lines.push(String::from("```rotom"));
        for stmt in expansion {
            lines.push(stmt.to_string());
        }
        lines.push(String::from("```"));
    }

    lines.join("\n")
}

/// Returns hover markdown for built-in rotom language constructs, or `None` if
/// the word is not a built-in.
fn builtin_hover(word: &str) -> Option<String> {
    match word {
        "Menu" | "MenuGlobal" => Some(
            "# Menu builder\n\n\
             Builds a menu from `label -> target` entries. `Menu` stores literal entry text in the \
             script's local archive; `MenuGlobal` uses the game's global menu archive.\n\n\
             Use `(label, hover) -> target` for selection-dependent help text. Diamond/Pearl and \
             Platinum use a list menu for these entries; HGSS shows the help text on the top screen."
                .to_string(),
        ),
        "anchor" => Some(
            "# Menu.anchor\n\nSelects the horizontal anchor on Platinum. Right anchoring is available for one-column normal and auto-width list menus."
                .to_string(),
        ),
        "position" => Some(
            "# Menu.position\n\nSets the menu position as `(x, y)` tile coordinates.".to_string(),
        ),
        "cursor" => Some("# Menu.cursor\n\nSets the initially selected entry index (zero-indexed).".to_string()),
        "prompt" => Some("# Menu.prompt\n\nShows a message before opening the menu.".to_string()),
        "width" => Some(
            "# Menu.width\n\nSets the Platinum list-menu window width and enables list mode."
                .to_string(),
        ),
        "columns" => {
            Some("# Menu.columns\n\nSets the number of columns in a Diamond/Pearl or Platinum normal menu.".to_string())
        }
        "scrollable" => {
            Some("# Menu.scrollable\n\nSelects list-menu mode in Diamond/Pearl or Platinum. The argument defaults to `true`.".to_string())
        }
        "cancel" => {
            Some(
                "# Menu.cancel\n\nSets the B-cancel target. The `entry -> target` form also adds a selectable cancel entry."
                    .to_string(),
            )
        }
        "format" => Some(
            "# format\n\
             \n\
             (built-in)\n\
             \n\
             Word-wraps a message string to fit the dialog box, inserting line breaks \
             automatically based on glyph widths.\n\
             \n\
             Source line breaks become `\\n` on the first line of a window and \
             `\\f` afterward. Blank lines clear the window with `\\r`. \
             Empty opening and closing lines are ignored. Explicit markers take \
             precedence over source breaks. Lines that are too wide produce a \
             warning and are wrapped automatically, which may add window clears.\n\
             \n\
             ## Parameters\n\
             - `string` - the message text"
                .to_string(),
        ),
        _ => None,
    }
}

fn format_param_desc(p: &rotom::database::ParamDef) -> String {
    let mut desc = format!("- `{}`", p.name);
    let _ = write!(desc, " ({:?})", p.param_type);
    if p.optional {
        desc.push_str(" - *optional*");
    }
    if let Some(default) = &p.default {
        let _ = write!(desc, ", default: `{default}`");
    }
    if let Some(const_val) = &p.const_value {
        let _ = write!(desc, ", const: `{const_val}`");
    }
    desc
}

/// Extract the complete identifier word surrounding the given byte offset.
///
/// Returns the byte offset where the word starts and the word itself, or `None`
/// if no word contains or touches `byte_offset`.
pub fn extract_word(source: &str, byte_offset: usize) -> Option<(usize, String)> {
    let before = &source[..byte_offset.min(source.len())];

    // Walk backward to find the start of the current identifier.
    let start = before
        .rfind(|c: char| !rotom::compiler::lexer::is_identifier_char(c))
        .map_or(0, |i| {
            i + before[i..].chars().next().map_or(1, char::len_utf8)
        });

    // Walk forward from the cursor to find the end.
    let after = &source[byte_offset.min(source.len())..];
    let end_forward = after
        .find(|c: char| !rotom::compiler::lexer::is_identifier_char(c))
        .unwrap_or(after.len());

    let word = &source[start..byte_offset.min(source.len()) + end_forward];
    if word.is_empty() {
        None
    } else {
        Some((start, word.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::test_project_context;
    use rotom::database::ConstantDb;

    fn test_project(workspace: uxie::Workspace, constants: ConstantDb) -> rotom::ProjectContext {
        test_project_context(
            workspace,
            &DatabaseV2::test_platinum_path(),
            rotom::GameFamily::Platinum,
            constants,
        )
    }

    fn empty_test_project() -> rotom::ProjectContext {
        test_project(
            uxie::Workspace::new(std::path::PathBuf::new(), uxie::game::Game::Platinum),
            ConstantDb::new(),
        )
    }

    fn position_at(source: &str, needle: &str) -> LspPosition {
        let offset = source.find(needle).expect("needle not found");
        let pos = SourceMap::new(source).byte_to_position(offset);
        LspPosition {
            line: pos.line,
            character: pos.character,
        }
    }

    fn hover_markdown(hover: Hover) -> String {
        match hover.contents {
            HoverContents::Markup(markup) => markup.value,
            other => panic!("expected markup hover, got {other:?}"),
        }
    }

    #[test]
    fn format_call_preserves_optional_destination() {
        for (expression, expected) in [
            ("Lookup(1)", "Lookup(1)"),
            ("Lookup(1).into(VAR_RESULT)", "Lookup(1).into(VAR_RESULT)"),
            (
                "Lookup(Nested(2).into(VAR_INNER)).into(VAR_RESULT)",
                "Lookup(Nested(2).into(VAR_INNER)).into(VAR_RESULT)",
            ),
        ] {
            let source = format!("alias {expression} as RESULT\n");
            let ast = parse_source(&source).expect("parse call alias");
            let (value, _) = find_alias_in_items(&ast.items, "RESULT").expect("call alias");
            assert_eq!(format_expr(&value), expected);
        }
    }

    // ── extract_word ──

    #[test]
    fn test_extract_word_basic() {
        let source = "    Message 1";
        assert_eq!(extract_word(source, 8), Some((4, "Message".to_string())));
    }

    #[test]
    fn test_extract_word_with_dot() {
        let source = "Jump .start";
        assert_eq!(extract_word(source, 8), Some((5, ".start".to_string())));
    }

    #[test]
    fn test_extract_word_empty() {
        let source = "    ";
        assert_eq!(extract_word(source, 2), None);
    }

    // ── resolve_text_archive_by_get_std_msg_naix ──

    #[test]
    fn test_get_std_msg_naix_pattern() {
        // "script T #1:\n    " = 0-17
        // "GetStdMsgNaix 0, VAR_SPECIAL_RESULT\n" at 17; "0" is at 31, "VAR_SPECIAL_RESULT" at 34
        // "    MsgBoxExtern VAR_SPECIAL_RESULT, 51\n" follows
        let source = "script T #1:\n    GetStdMsgNaix 0, VAR_SPECIAL_RESULT\n    MsgBoxExtern VAR_SPECIAL_RESULT, 51\n";
        let Some(ast) = parse_source(source) else {
            panic!("parse failed")
        };
        // Locate the offset of "51" to simulate hovering on it.
        let offset_51 = source.find(", 51").unwrap() + 2;
        let result = find_command_at_offset(&ast.items, offset_51);
        assert!(
            result.is_some(),
            "find_command_at_offset should find MsgBoxExtern"
        );
        let (cmd, args, idx) = result.unwrap();
        assert_eq!(cmd, "MsgBoxExtern");
        assert_eq!(idx, 1);
        // First arg should be VAR_SPECIAL_RESULT (an Identifier)
        assert!(
            matches!(&args[0].node, ExpressionKind::Identifier(id) if id == "VAR_SPECIAL_RESULT")
        );
        // Now check that resolve_text_archive_by_get_std_msg_naix returns Some(0)
        let var_expr = &args[0];
        let archive_id = crate::message_refs::resolve_text_archive_by_get_std_msg_naix(
            &ast.items, offset_51, var_expr,
        );
        assert_eq!(
            archive_id,
            Some(0),
            "should resolve archive 0 from GetStdMsgNaix"
        );
    }

    // ── find_command_at_offset ──

    #[test]
    fn test_find_message_arg_index_first() {
        let source = "script Test #1:\n    Message 0\n";
        let Some(ast) = parse_source(source) else {
            panic!("parse failed")
        };
        // "script Test #1:\n    " = 0-19, "M"=20, "Message "=20-27, "0"=28
        assert_eq!(
            find_command_at_offset(&ast.items, 28).map(|(cmd, _, idx)| (idx, cmd)),
            Some((0, "Message"))
        );
    }

    #[test]
    fn test_find_multi_arg_index() {
        let source = "script Test #1:\n    CallScript 1, 2\n";
        let Some(ast) = parse_source(source) else {
            panic!("parse failed")
        };
        // "script Test #1:\n    " = 0-19, "CallScript "=20-30, "1"=31, "2"=34
        assert_eq!(
            find_command_at_offset(&ast.items, 31).map(|(cmd, _, idx)| (idx, cmd)),
            Some((0, "CallScript"))
        );
        assert_eq!(
            find_command_at_offset(&ast.items, 34).map(|(cmd, _, idx)| (idx, cmd)),
            Some((1, "CallScript"))
        );
    }

    #[test]
    fn test_find_arg_index_on_command_name_only() {
        let source = "script Test #1:\n    Message 0\n";
        let Some(ast) = parse_source(source) else {
            panic!("parse failed")
        };
        // "Message" starts at byte 20; cursor is on command name, not an arg
        assert!(find_command_at_offset(&ast.items, 20).is_none());
    }

    #[test]
    fn compute_hover_shows_command_docs() {
        let source = "script Test #1:\n    Message 0\n";
        let project = empty_test_project();

        let hover = compute_hover(source, position_at(source, "Message"), Some(&project), None)
            .expect("expected hover");

        let markdown = hover_markdown(hover);
        assert!(markdown.starts_with("# Message"));
        assert!(markdown.contains("## Parameters:"));
    }

    #[test]
    fn compute_hover_shows_builtin_format_docs() {
        let source = "script Test #1:\n    Message format(\"hello\")\n";

        let hover = compute_hover(source, position_at(source, "format"), None, None)
            .expect("expected hover");

        assert!(hover_markdown(hover).contains("Word-wraps a message string"));
    }

    /// Checks message layout in hover responses using temporary archive files.
    #[test]
    fn compute_hover_formats_message_windows() {
        let cases = [
            ("Hello, trainer!", "Hello, trainer!"),
            (
                r"I had a battle the other day, and my\nPokémon’s HP got low.\rI thought we were done for.\rAnd then, all of a sudden, my Pokémon\nate the Berry it was holding! Whew!",
                "I had a battle the other day, and my\\n\n> Pokémon’s HP got low.\\r\n>\n> I thought we were done for.\\r\n>\n> And then, all of a sudden, my Pokémon\\n\n> ate the Berry it was holding! Whew!",
            ),
            (
                r"First line\nSecond line\fThird line\fFourth line\rNew window\nSecond line",
                "First line\\n\n> Second line\\f\n> Third line\\f\n> Fourth line\\r\n>\n> New window\\n\n> Second line",
            ),
            (r"End\n", r"End\n"),
            (r"End\r", r"End\r"),
            (r"End\f", r"End\f"),
            (r"\n\r\f", "\\n\n> \\r\n>\n> \\f"),
            (
                r"# *Pokémon* [VAR 0x0100(0)] `code` ``` ~~~ \q \",
                r"# *Pokémon* [VAR 0x0100(0)] `code` ``` ~~~ \q \",
            ),
            (
                "First\r\nSecond\rThird\nFourth",
                "First\n> Second\n> Third\n> Fourth",
            ),
            ("Before\n```\nAfter", "Before\n> ```\n> After"),
        ];
        let temp = tempfile::tempdir().unwrap();
        let archives = temp.path().join("expanded/textArchives");
        std::fs::create_dir_all(&archives).unwrap();
        let messages: Vec<_> = cases
            .iter()
            .map(|(text, _)| serde_json::json!({ "en_US": text }))
            .collect();
        std::fs::write(
            archives.join("0199.json"),
            serde_json::to_vec(&serde_json::json!({ "messages": messages })).unwrap(),
        )
        .unwrap();
        let project = test_project(
            uxie::Workspace::new(temp.path().to_path_buf(), uxie::game::Game::Platinum),
            ConstantDb::new(),
        );

        for (index, (_, expected)) in cases.iter().enumerate() {
            let source = format!("script Test #1:\n    MessageFromBank 199, {index}\n");
            let offset = source.rfind(&index.to_string()).unwrap();
            // Editors send the position after the number when the right half of its
            // last digit is hovered.
            let [hover, end_hover] = [offset, offset + index.to_string().len()].map(|offset| {
                let position = SourceMap::new(&source).byte_to_position(offset);
                compute_hover(
                    &source,
                    LspPosition {
                        line: position.line,
                        character: position.character,
                    },
                    Some(&project),
                    None,
                )
                .expect("expected message hover")
            });
            assert_eq!(hover, end_hover, "message case {index}");
            let fence = if expected.contains("```") {
                "````"
            } else {
                "```"
            };
            assert_eq!(
                hover_markdown(hover),
                format!(
                    "**{index}**\n\nHex: `0x{index:x}`\n\n> {fence}text\n> «{expected}»\n> {fence}"
                ),
                "message case {index}",
            );
        }
    }

    /// Menu entries must show the text the game shows, from the archive chosen by
    /// the command that started the menu.
    #[test]
    fn compute_hover_reads_menu_entries_from_the_menus_archive() {
        let temp = tempfile::tempdir().unwrap();
        let archives = temp.path().join("expanded/textArchives");
        std::fs::create_dir_all(&archives).unwrap();
        for (name, text) in [("0010.json", "Script text"), ("0361.json", "Shared text")] {
            std::fs::write(
                archives.join(name),
                serde_json::json!({ "messages": [{ "en_US": text }] }).to_string(),
            )
            .unwrap();
        }
        let mut workspace =
            uxie::Workspace::new(temp.path().to_path_buf(), uxie::game::Game::Platinum);
        workspace.global_script_table = uxie::script_file::GlobalScriptTable::from_entries(vec![
            uxie::script_file::GlobalScriptEntry::new(2000, 10, 10, "Test"),
        ]);
        let project = test_project(workspace, ConstantDb::new());
        let source = "script Test #1:
    AddMenuEntryImm 0, 0
    InitLocalTextMenu 1, 1, 0, 1, VAR_RESULT
    AddMenuEntryImm 0, 0
    InitGlobalTextMenu 1, 1, 0, 1, VAR_RESULT
    AddMenuEntryImm 0, 0
    AddMenuEntry 0, 1
    InitLocalTextListMenu 1, 1, 0, 1, VAR_RESULT
    AddListMenuEntry 0, 255, 0
";

        for (line, expected) in [
            (1, "Script text"),
            (3, "Script text"),
            (5, "Shared text"),
            (6, "Shared text"),
            (8, "Script text"),
        ] {
            let text = source.lines().nth(line).unwrap();
            let hover = compute_hover(
                source,
                LspPosition {
                    line: line as u32,
                    character: text.find(" 0").unwrap() as u32 + 1,
                },
                Some(&project),
                Some(&temp.path().join("expanded/scripts/0010.rotom")),
            )
            .expect("expected menu entry hover");

            let markdown = hover_markdown(hover);
            assert!(markdown.contains(expected), "line {line}: {markdown}");
        }
    }

    #[test]
    fn compute_hover_shows_menu_builder_docs() {
        let source = "script Test #1:\n    Menu(10 -> Target)\n";
        let hover = compute_hover(source, position_at(source, "Menu"), None, None)
            .expect("expected menu builder hover");

        assert!(hover_markdown(hover).contains("Builds a menu"));
    }

    #[test]
    fn compute_hover_shows_constant_value() {
        let source = "script Test #1:\n    Message MSG_TEST\n";
        let mut symbols = uxie::SymbolTable::new();
        symbols.insert_define("MSG_TEST".to_string(), 42);
        let mut constants = ConstantDb::new();
        constants.load_decomp_symbols(".", symbols);
        let project = test_project(
            uxie::Workspace::new(std::path::PathBuf::new(), uxie::game::Game::Platinum),
            constants,
        );

        let hover = compute_hover(
            source,
            position_at(source, "MSG_TEST"),
            Some(&project),
            None,
        )
        .expect("expected hover");

        let markdown = hover_markdown(hover);
        assert!(markdown.contains("**MSG_TEST**"));
        assert!(markdown.contains("Constant value: `42`"));
    }

    #[test]
    fn compute_hover_applies_file_directives_from_project_context() {
        let temp = tempfile::tempdir().unwrap();
        let source_path = temp.path().join("test.rotom");
        let source = "#define MSG_TEST 42\nscript Test #1:\n    Message MSG_TEST\n    End\n";
        let offset = source.rfind("MSG_TEST").unwrap();
        let position = SourceMap::new(source).byte_to_position(offset);
        let mut constants = ConstantDb::new();
        constants.load_decomp_symbols(temp.path(), uxie::SymbolTable::new());
        let project = test_project(
            uxie::Workspace::new(temp.path().to_path_buf(), uxie::game::Game::Platinum),
            constants,
        );

        let hover = compute_hover(
            source,
            LspPosition {
                line: position.line,
                character: position.character,
            },
            Some(&project),
            Some(&source_path),
        )
        .expect("expected hover");

        assert!(hover_markdown(hover).contains("Constant value: `42`"));
    }

    #[test]
    fn compute_hover_shows_alias_and_numeric_values() {
        let source =
            "alias 0x2A as MSG_ALIAS\nscript Test #1:\n    Message MSG_ALIAS\n    Message 43\n";

        let alias_hover = compute_hover(source, position_at(source, "MSG_ALIAS"), None, None)
            .expect("expected alias hover");
        assert!(hover_markdown(alias_hover).contains("Alias value: `42`"));

        let number_hover = compute_hover(source, position_at(source, "43"), None, None)
            .expect("expected number hover");
        assert!(hover_markdown(number_hover).contains("Hex: `0x2b`"));
    }

    fn ws_with_platinum_global_table() -> uxie::Workspace {
        let mut ws = uxie::Workspace::new(std::path::PathBuf::new(), uxie::game::Game::Platinum);
        ws.global_script_table = uxie::script_file::GlobalScriptTable::platinum_western_hardcoded();
        ws
    }

    #[test]
    fn compute_hover_shows_global_script_resolution() {
        // CallCommonScript 2050 -> Common Scripts range (min 2000, file 211),
        // i.e. the 51st script in file 211.
        let source = "script Test #1:\n    CallCommonScript 2050\n";
        let project = test_project(ws_with_platinum_global_table(), ConstantDb::new());

        let hover = compute_hover(source, position_at(source, "2050"), Some(&project), None)
            .expect("expected hover");

        let markdown = hover_markdown(hover);
        assert!(markdown.contains("Global script:"), "{markdown}");
        assert!(markdown.contains("**Common Scripts**"), "{markdown}");
        assert!(markdown.contains("file `211`"), "{markdown}");
        assert!(markdown.contains("script `#51`"), "{markdown}");
    }

    #[test]
    fn compute_hover_resolves_global_module_ref() {
        let temp = tempfile::tempdir().unwrap();
        let scripts = temp.path().join("scripts");
        std::fs::create_dir(&scripts).unwrap();
        std::fs::write(scripts.join("0211.rotom"), "script NewGame #2:\n    End\n").unwrap();
        let mut workspace =
            uxie::Workspace::new(temp.path().to_path_buf(), uxie::game::Game::Platinum);
        workspace.scripts.load_dspre_script_dir(&scripts).unwrap();
        workspace.global_script_table = uxie::script_file::GlobalScriptTable::from_entries(vec![
            uxie::script_file::GlobalScriptEntry::new(2000, 211, 213, "Common Scripts"),
        ]);
        let project = test_project(workspace, ConstantDb::new());
        let source = "script Test #1:\n    CallCommonScript CommonScripts::NewGame\n    End\n";

        let hover = compute_hover(source, position_at(source, "NewGame"), Some(&project), None)
            .expect("expected module hover");

        let markdown = hover_markdown(hover);
        assert!(markdown.contains("Global script ID: `2001`"), "{markdown}");
        assert!(
            markdown.contains("Canonical module: `CommonScripts`"),
            "{markdown}"
        );
    }

    #[test]
    fn compute_hover_no_global_script_info_without_workspace() {
        // Without a workspace, the numeric hover must not gain a global-script
        // annotation (the table is unavailable).
        let source = "script Test #1:\n    CallCommonScript 2050\n";

        let hover =
            compute_hover(source, position_at(source, "2050"), None, None).expect("expected hover");

        assert!(
            !hover_markdown(hover).contains("Global script:"),
            "no global-script info without workspace"
        );
    }

    #[test]
    fn compute_hover_no_global_script_info_for_local_script_id() {
        // Local script IDs (< 2000) do not resolve in the global table.
        let source = "script Test #1:\n    CallCommonScript 5\n";
        let project = test_project(ws_with_platinum_global_table(), ConstantDb::new());

        let hover = compute_hover(source, position_at(source, "5"), Some(&project), None)
            .expect("expected hover");

        assert!(
            !hover_markdown(hover).contains("Global script:"),
            "local script ID must not be annotated"
        );
    }
}
