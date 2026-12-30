use std::path::Path;

use tower_lsp::lsp_types::{InlayHint, InlayHintKind, InlayHintLabel, Position as LspPosition};

use rotom::compiler::{ast::StatementKind, sourcemap::SourceMap};
use rotom::database::DatabaseV2;

use crate::hover::extract_word;
use crate::message_refs::resolve_message_args;
use crate::util::parse_source;

/// Longest message preview, in characters.
const MESSAGE_PREVIEW_CHARS: usize = 20;

/// Produce inlay hints showing command parameter names before each argument,
/// and the start of the message text after each message ID.
///
/// Renders as ghost text inline:
/// - Call-style: `GiveItem(/*item:*/5, /*quantity:*/1)`
/// - Space-separated: `GiveItem /*item:*/5 /*quantity:*/1`
/// - Message ID: `Message /*text_slot:*/0 /*«Hello there! Welcome…»*/`
///
/// `project` supplies the commands and messages, and `source_path` the script's
/// text archive. Returns no hints without a project. May load text archives from
/// disk into the project's workspace.
pub fn compute_inlay_hints(
    source: &str,
    project: Option<&rotom::ProjectContext>,
    source_path: Option<&Path>,
) -> Vec<InlayHint> {
    let Some(project) = project else {
        return Vec::new();
    };
    let db = project.db();
    let Some(ast) = parse_source(source) else {
        return Vec::new();
    };

    let map = SourceMap::new(source);
    let mut hints = Vec::new();

    for item in &ast.items {
        walk_statement(&item.node, db, &map, &mut hints);
    }

    let Some(workspace) = project.workspace() else {
        return hints;
    };
    let mut file_constants = None;
    if let Some(script_dir) = source_path.and_then(Path::parent)
        && (source.contains("#include") || source.contains("#define"))
    {
        let mut constants = project.project_constants().clone();
        let _ = constants.apply_directives(script_dir, source, &ast.items);
        file_constants = Some(constants);
    }
    let constants = file_constants
        .as_ref()
        .unwrap_or_else(|| project.project_constants());
    let script_name = source_path.and_then(|path| workspace.script_name(path));

    for (_, arg, (archive_id, msg_index)) in resolve_message_args(
        &ast.items,
        workspace,
        db,
        script_name.as_deref(),
        Some(constants),
    ) {
        let Some(text) = workspace.read_message(archive_id, msg_index) else {
            continue;
        };
        // Spans include the spaces and comments up to the next token.
        let id_end = extract_word(source, arg.span.start)
            .map_or(arg.span.end, |(start, word)| start + word.len());
        let pos = map.byte_to_position(id_end);
        hints.push(InlayHint {
            position: LspPosition {
                line: pos.line,
                character: pos.character,
            },
            label: InlayHintLabel::String(format!("«{}»", message_preview(&text))),
            kind: None,
            text_edits: None,
            tooltip: None,
            padding_left: Some(true),
            padding_right: Some(false),
            data: None,
        });
    }

    hints
}

/// Shorten message text to a single line of about [`MESSAGE_PREVIEW_CHARS`].
///
/// Line breaks become spaces and control codes like `{STRVAR_1, 3, 0, 0}`
/// become `{…}`, so they don't use up the preview. Cut text ends in `…`.
fn message_preview(text: &str) -> String {
    let text = text
        .replace("\\n", " ")
        .replace("\\r", " ")
        .replace("\\f", " ");
    let mut chars = text.trim().chars();
    let mut preview = String::new();
    while let Some(ch) = chars.next() {
        if preview.chars().count() >= MESSAGE_PREVIEW_CHARS {
            preview.truncate(preview.trim_end().len());
            preview.push('…');
            break;
        }
        match ch {
            '{' => {
                chars.find(|c| *c == '}');
                preview.push_str("{…}");
            }
            ch if ch.is_control() => preview.push(' '),
            ch => preview.push(ch),
        }
    }
    preview
}

fn walk_statement(
    stmt: &rotom::compiler::ast::StatementKind,
    db: &DatabaseV2,
    map: &SourceMap,
    hints: &mut Vec<InlayHint>,
) {
    match stmt {
        StatementKind::ScriptCommand { command, args } => {
            if let Ok(cmd) = db.get_command(command) {
                for (i, arg) in args.iter().enumerate() {
                    if let Some(param) = cmd.params.get(i) {
                        let pos = map.byte_to_position(arg.span.start);
                        hints.push(InlayHint {
                            position: LspPosition {
                                line: pos.line,
                                character: pos.character,
                            },
                            label: InlayHintLabel::String(if param.optional {
                                format!("[{}]: ", param.name)
                            } else {
                                format!("{}: ", param.name)
                            }),
                            kind: Some(InlayHintKind::PARAMETER),
                            text_edits: None,
                            tooltip: None,
                            padding_left: Some(false),
                            padding_right: Some(false),
                            data: None,
                        });
                    }
                }
            }
        }
        StatementKind::IfStatement {
            condition,
            body,
            elseblock,
            ..
        } => {
            walk_expression(condition, db, map, hints);
            for stmt in body {
                walk_statement(&stmt.node, db, map, hints);
            }
            if let Some(else_b) = elseblock {
                for stmt in else_b {
                    walk_statement(&stmt.node, db, map, hints);
                }
            }
        }
        StatementKind::WhileStatement {
            condition, body, ..
        } => {
            walk_expression(condition, db, map, hints);
            for stmt in body {
                walk_statement(&stmt.node, db, map, hints);
            }
        }
        StatementKind::MatchStatement {
            subject,
            cases,
            default,
            ..
        } => {
            walk_expression(subject, db, map, hints);
            for case in cases {
                for val in &case.values {
                    walk_expression(val, db, map, hints);
                }
                for stmt in &case.body {
                    walk_statement(&stmt.node, db, map, hints);
                }
            }
            if let Some(default) = default {
                for stmt in default {
                    walk_statement(&stmt.node, db, map, hints);
                }
            }
        }
        StatementKind::Function { body, .. } | StatementKind::Action { body, .. } => {
            for stmt in body {
                walk_statement(&stmt.node, db, map, hints);
            }
        }
        StatementKind::AliasStatement { value, .. } => {
            walk_expression(value, db, map, hints);
        }
        _ => {}
    }
}

/// Visits `expr` and adds hints from nested movement statements to `hints`.
///
/// Uses `db` for parameter names and `map` for source positions.
#[allow(clippy::only_used_in_recursion)]
fn walk_expression(
    expr: &rotom::compiler::ast::Expression,
    db: &DatabaseV2,
    map: &SourceMap,
    hints: &mut Vec<InlayHint>,
) {
    match &expr.node {
        rotom::compiler::ast::ExpressionKind::Prefix { id, .. } => {
            walk_expression(id, db, map, hints);
        }
        rotom::compiler::ast::ExpressionKind::Infix { left, right, .. } => {
            walk_expression(left, db, map, hints);
            walk_expression(right, db, map, hints);
        }
        rotom::compiler::ast::ExpressionKind::Call {
            function,
            args,
            destination,
        } => {
            walk_expression(function, db, map, hints);
            for arg in args {
                walk_expression(arg, db, map, hints);
            }
            if let Some(destination) = destination {
                walk_expression(destination, db, map, hints);
            }
        }
        rotom::compiler::ast::ExpressionKind::InlineAction { body } => {
            for stmt in body {
                walk_statement(&stmt.node, db, map, hints);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Platinum project in `root` without any script or map data.
    fn test_project(root: &Path) -> rotom::ProjectContext {
        crate::util::test_project_context(
            uxie::Workspace::new(root.to_path_buf(), uxie::game::Game::Platinum),
            &DatabaseV2::test_platinum_path(),
            rotom::GameFamily::Platinum,
            rotom::ConstantDb::new(),
        )
    }

    fn label_text(hint: &InlayHint) -> &str {
        match &hint.label {
            InlayHintLabel::String(label) => label,
            InlayHintLabel::LabelParts(_) => panic!("expected string label"),
        }
    }

    #[test]
    fn no_database_or_parse_error_produces_no_hints() {
        let project = test_project(Path::new(""));
        assert!(compute_inlay_hints("script Test #1:\n    Message 0\n", None, None).is_empty());
        assert!(
            compute_inlay_hints("script Test #1:\n    Message (\n", Some(&project), None)
                .is_empty()
        );
    }

    #[test]
    fn command_arguments_get_parameter_name_hints() {
        let source = "script Test #1:\n    Message 0\n";

        let hints = compute_inlay_hints(source, Some(&test_project(Path::new(""))), None);

        assert_eq!(hints.len(), 1);
        assert!(label_text(&hints[0]).ends_with(": "));
        assert_eq!(hints[0].kind, Some(InlayHintKind::PARAMETER));
        assert_eq!(
            hints[0].position,
            LspPosition {
                line: 1,
                character: 12,
            }
        );
    }

    #[test]
    fn nested_block_commands_are_walked() {
        let source = "script Test #1:\n\
if true then\n\
    Message 0\n\
else if false then\n\
    Message 1\n\
else\n\
    Message 2\n\
endif\n\
while true do\n\
    Message 3\n\
    if true then\n\
        Message 4\n\
    endif\n\
endwhile\n";

        let hints = compute_inlay_hints(source, Some(&test_project(Path::new(""))), None);

        assert_eq!(hints.len(), 5);
        assert_eq!(hints[0].position.line, 2);
        assert_eq!(hints[1].position.line, 4);
        assert_eq!(hints[2].position.line, 6);
        assert_eq!(hints[3].position.line, 9);
        assert_eq!(hints[4].position.line, 11);
    }

    /// Previews must show the text the game shows: menu entries read the archive
    /// chosen by the command that started the menu, not always the shared one, and
    /// 255 as their second text means none.
    #[test]
    fn message_ids_get_text_previews() {
        let temp = tempfile::tempdir().unwrap();
        let archives = temp.path().join("expanded/textArchives");
        std::fs::create_dir_all(&archives).unwrap();
        for (name, messages) in [
            (
                "0010.json",
                r#"["Short", "Hi, {STRVAR_1, 3, 0, 0}!\\nHow are you today?", "Real\nbreak", " "]"#,
            ),
            ("0361.json", r#"["Shared"]"#),
        ] {
            let mut messages: Vec<String> = serde_json::from_str(messages).unwrap();
            messages.resize(256, "Filler".to_string());
            let messages: Vec<_> = messages
                .iter()
                .map(|text| serde_json::json!({ "en_US": text }))
                .collect();
            std::fs::write(
                archives.join(name),
                serde_json::json!({ "messages": messages }).to_string(),
            )
            .unwrap();
        }
        let source = "script Test #1:
    Message 0
    Message 1
    Message 2 // comment
    Message 3
    Message 999
    Message \"Inline\"
    AddMenuEntryImm 0, 0
    InitLocalTextMenu 1, 1, 0, 1, VAR_RESULT
    AddMenuEntryImm 0, 0
    InitGlobalTextMenu 1, 1, 0, 1, VAR_RESULT
    AddMenuEntryImm 0, 0
    AddListMenuEntry 0, 0, 0
    AddListMenuEntry 0, 255, 0
    Menu(0 -> Test).prompt(2)
    MenuGlobal((0, 0) -> Test)
    AddMenuEntryImm GREETING, 0
alias 0 as GREETING
";
        let mut workspace =
            uxie::Workspace::new(temp.path().to_path_buf(), uxie::game::Game::Platinum);
        workspace.global_script_table = uxie::script_file::GlobalScriptTable::from_entries(vec![
            uxie::script_file::GlobalScriptEntry::new(2000, 10, 10, "Test"),
        ]);
        let project = crate::util::test_project_context(
            workspace,
            &DatabaseV2::test_platinum_path(),
            rotom::GameFamily::Platinum,
            rotom::ConstantDb::new(),
        );

        let hints = compute_inlay_hints(
            source,
            Some(&project),
            Some(&temp.path().join("expanded/scripts/0010.rotom")),
        );

        let previews: Vec<_> = hints
            .iter()
            .filter(|hint| hint.kind.is_none())
            .map(|hint| {
                (
                    hint.position.line,
                    hint.position.character,
                    label_text(hint),
                )
            })
            .collect();
        assert_eq!(
            previews,
            [
                (1, 13, "«Short»"),
                (2, 13, "«Hi, {…}! How are you…»"),
                (3, 13, "«Real break»"),
                (7, 21, "«Short»"),
                (9, 21, "«Short»"),
                (11, 21, "«Shared»"),
                (12, 22, "«Shared»"),
                (12, 25, "«Shared»"),
                (13, 22, "«Shared»"),
                (14, 28, "«Real break»"),
                (14, 10, "«Short»"),
                (15, 17, "«Shared»"),
                (15, 20, "«Shared»"),
                (16, 28, "«Shared»"),
            ]
        );
    }
}
