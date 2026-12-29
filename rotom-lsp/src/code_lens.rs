use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use tower_lsp::lsp_types::{CodeLens, Command, Location, Position, Range, Url};

use rotom::ProjectContext;
use rotom::compiler::{
    ast::{ExpressionKind, ScriptHeader, Statement, StatementKind},
    sourcemap::SourceMap,
};
use rotom::database::{DatabaseV2, ParamType};

use crate::message_refs::MessageRef;
use crate::util::{byte_span_to_location, byte_span_to_range, parse_source};

/// True when the URI points to a supported text-archive JSON.
pub fn is_message_archive_uri(uri: &Url) -> bool {
    let Some(path) = uri.to_file_path().ok() else {
        return false;
    };
    is_message_archive_path(&path)
}

/// True when the path points to a supported text-archive JSON.
pub fn is_message_archive_path(path: &Path) -> bool {
    if path.extension().and_then(|s| s.to_str()) != Some("json") {
        return false;
    }
    // Match on path components, not a substring of the rendered path: `res/text`
    // would never match backslash-separated paths on Windows (the primary
    // platform). DSPRE archives live in `.../textArchives/<id>.json`; Platinum
    // decomp in `.../res/text/<name>.json`; HGSS decomp in
    // `.../msgdata/msg/<name>.json`.
    let mut rev = path.components().rev();
    rev.next(); // file name
    let parent = rev.next().and_then(|c| c.as_os_str().to_str());
    let grandparent = rev.next().and_then(|c| c.as_os_str().to_str());
    parent == Some("textArchives")
        || (parent == Some("text") && grandparent == Some("res"))
        || (parent == Some("msg") && grandparent == Some("msgdata"))
}

/// True when the URI is a `.rotom` script (diagnostics, completion, etc.).
pub fn is_rotom_script_uri(uri: &Url) -> bool {
    uri.to_file_path()
        .ok()
        .and_then(|p| p.extension().and_then(|s| s.to_str()).map(|s| s == "rotom"))
        .unwrap_or(false)
}

/// Produce `CodeLens` hints for a Rotom source file.
///
/// Shows reference counts above scripts, labels, aliases, and actions.
pub fn compute_script_code_lens(
    source: &str,
    uri: &Url,
    project: Option<&ProjectContext>,
    global_refs: Option<&HashMap<String, Vec<Location>>>,
) -> Vec<CodeLens> {
    let Some(ast) = parse_source(source) else {
        return Vec::new();
    };

    let map = SourceMap::new(source);
    let mut refs: HashMap<String, Vec<Location>> = HashMap::new();
    let mut aliases = HashSet::new();

    collect_alias_names(&ast.items, &mut aliases);
    count_refs(
        &ast.items,
        uri,
        &map,
        &mut refs,
        project.map(ProjectContext::db),
        &aliases,
    );

    let mut lenses = Vec::new();
    emit_lenses(&ast.items, uri, &map, &refs, global_refs, &mut lenses);
    lenses
}

/// One resolved cross-file global script reference.
pub struct GlobalScriptRef {
    pub target_path: PathBuf,
    pub target_label: String,
    pub location: Location,
}

/// Collect resolved `Module::Label` references from one script source.
pub fn collect_global_script_refs(
    source: &str,
    uri: &Url,
    project: &ProjectContext,
) -> Vec<GlobalScriptRef> {
    let Some(ast) = parse_source(source) else {
        return Vec::new();
    };
    let map = SourceMap::new(source);
    let mut refs = Vec::new();
    collect_global_script_refs_in_items(&ast.items, uri, &map, project, &mut refs);
    refs
}

fn collect_global_script_refs_in_items(
    items: &[Statement],
    uri: &Url,
    map: &SourceMap,
    project: &ProjectContext,
    refs: &mut Vec<GlobalScriptRef>,
) {
    for item in items {
        match &item.node {
            StatementKind::ScriptCommand { command, args }
                if project.db().is_global_script_call(command) =>
            {
                if let Some(argument) = args.first()
                    && let ExpressionKind::ModuleRef { module, label } = &argument.node
                    && let Ok(resolved) = project.resolve_global_script_ref(module, label)
                {
                    refs.push(GlobalScriptRef {
                        target_path: resolved.path,
                        target_label: resolved.symbol.name,
                        location: byte_span_to_location(uri, &argument.span, map),
                    });
                }
            }
            StatementKind::Function { body, .. } | StatementKind::Action { body, .. } => {
                collect_global_script_refs_in_items(body, uri, map, project, refs);
            }
            StatementKind::WhileStatement { body, .. } => {
                collect_global_script_refs_in_items(body, uri, map, project, refs);
            }
            StatementKind::IfStatement {
                body, elseblock, ..
            } => {
                collect_global_script_refs_in_items(body, uri, map, project, refs);
                if let Some(elseblock) = elseblock {
                    collect_global_script_refs_in_items(elseblock, uri, map, project, refs);
                }
            }
            StatementKind::MatchStatement { cases, default, .. } => {
                for case in cases {
                    collect_global_script_refs_in_items(&case.body, uri, map, project, refs);
                }
                if let Some(default) = default {
                    collect_global_script_refs_in_items(default, uri, map, project, refs);
                }
            }
            _ => {}
        }
    }
}

/// Build message-reference `CodeLens` entries for one archive JSON.
pub fn build_message_code_lens(
    archive_uri: &Url,
    entries: Vec<(usize, Vec<MessageRef>)>,
) -> Vec<CodeLens> {
    let mut lenses = Vec::new();
    for (line, refs) in entries {
        let references: Vec<Location> = refs
            .iter()
            .filter_map(|r| {
                let uri = Url::from_file_path(&r.script_path).ok()?;
                Some(Location {
                    uri,
                    range: Range {
                        start: Position {
                            line: r.line,
                            character: 0,
                        },
                        end: Position {
                            line: r.line,
                            character: 0,
                        },
                    },
                })
            })
            .collect();
        let line_u32 = u32::try_from(line).unwrap_or(u32::MAX);
        let position = Position {
            line: line_u32,
            character: 0,
        };
        lenses.push(CodeLens {
            range: Range {
                start: position,
                end: position,
            },
            command: Some(Command {
                title: format!(
                    "{} reference{}",
                    references.len(),
                    if references.len() == 1 { "" } else { "s" }
                ),
                command: "editor.action.showReferences".to_string(),
                arguments: Some(vec![
                    serde_json::json!(archive_uri.as_str()),
                    serde_json::json!(position),
                    serde_json::json!(references),
                ]),
            }),
            data: None,
        });
    }
    lenses
}

fn count_refs(
    items: &[Statement],
    uri: &Url,
    map: &SourceMap,
    refs: &mut HashMap<String, Vec<Location>>,
    db: Option<&DatabaseV2>,
    aliases: &HashSet<String>,
) {
    for item in items {
        match &item.node {
            StatementKind::Jump(expr) => {
                count_label_ref(expr, uri, map, refs);
                count_alias_refs_in_expr(expr, uri, map, refs, aliases);
            }
            StatementKind::ScriptCommand { command, args } => {
                if let Some(db) = db
                    && let Ok(cmd) = db.get_command(command)
                {
                    for (i, arg) in args.iter().enumerate() {
                        if let Some(param) = cmd.params.get(i)
                            && (param.param_type == ParamType::Label
                                || param.name == "relative_jump")
                        {
                            count_label_ref(arg, uri, map, refs);
                        }
                    }
                }
                for arg in args {
                    count_alias_refs_in_expr(arg, uri, map, refs, aliases);
                }
            }
            StatementKind::AliasStatement { value, .. } => {
                count_alias_refs_in_expr(value, uri, map, refs, aliases);
            }
            StatementKind::MenuBuilder {
                entries, config, ..
            } => {
                for entry in entries {
                    count_label_ref(&entry.target, uri, map, refs);
                    count_alias_refs_in_expr(&entry.label, uri, map, refs, aliases);
                    if let Some(hover) = &entry.hover {
                        count_alias_refs_in_expr(hover, uri, map, refs, aliases);
                    }
                    count_alias_refs_in_expr(&entry.target, uri, map, refs, aliases);
                }
                if let Some((x, y)) = &config.position {
                    count_alias_refs_in_expr(x, uri, map, refs, aliases);
                    count_alias_refs_in_expr(y, uri, map, refs, aliases);
                }
                for expr in [
                    &config.cursor,
                    &config.prompt,
                    &config.width,
                    &config.columns,
                ]
                .into_iter()
                .flatten()
                {
                    count_alias_refs_in_expr(expr, uri, map, refs, aliases);
                }
                if let Some(cancel) = &config.cancel
                    && !entries.iter().any(|entry| entry.target.span == cancel.span)
                {
                    count_label_ref(cancel, uri, map, refs);
                    count_alias_refs_in_expr(cancel, uri, map, refs, aliases);
                }
            }
            StatementKind::Function { headers, body } => {
                for slot in headers.iter().flat_map(ScriptHeader::slot_expressions) {
                    count_alias_refs_in_expr(slot, uri, map, refs, aliases);
                }
                count_refs(body, uri, map, refs, db, aliases);
            }
            StatementKind::Action { body, .. } => {
                count_refs(body, uri, map, refs, db, aliases);
            }
            StatementKind::WhileStatement { condition, body } => {
                count_alias_refs_in_expr(condition, uri, map, refs, aliases);
                count_refs(body, uri, map, refs, db, aliases);
            }
            StatementKind::IfStatement {
                condition,
                body,
                elseblock,
            } => {
                count_alias_refs_in_expr(condition, uri, map, refs, aliases);
                count_refs(body, uri, map, refs, db, aliases);
                if let Some(else_b) = elseblock {
                    count_refs(else_b, uri, map, refs, db, aliases);
                }
            }
            StatementKind::MatchStatement {
                subject,
                cases,
                default,
            } => {
                count_alias_refs_in_expr(subject, uri, map, refs, aliases);
                for case in cases {
                    for value in &case.values {
                        count_alias_refs_in_expr(value, uri, map, refs, aliases);
                    }
                    count_refs(&case.body, uri, map, refs, db, aliases);
                }
                if let Some(default) = default {
                    count_refs(default, uri, map, refs, db, aliases);
                }
            }
            _ => {}
        }
    }
}

fn collect_alias_names(items: &[Statement], aliases: &mut HashSet<String>) {
    for item in items {
        match &item.node {
            StatementKind::AliasStatement { name, .. } => {
                aliases.insert(name.clone());
            }
            StatementKind::Function { body, .. } | StatementKind::Action { body, .. } => {
                collect_alias_names(body, aliases);
            }
            StatementKind::WhileStatement { body, .. } => collect_alias_names(body, aliases),
            StatementKind::IfStatement {
                body, elseblock, ..
            } => {
                collect_alias_names(body, aliases);
                if let Some(else_b) = elseblock {
                    collect_alias_names(else_b, aliases);
                }
            }
            StatementKind::MatchStatement { cases, default, .. } => {
                for case in cases {
                    collect_alias_names(&case.body, aliases);
                }
                if let Some(default) = default {
                    collect_alias_names(default, aliases);
                }
            }
            _ => {}
        }
    }
}

fn count_label_ref(
    expr: &rotom::compiler::ast::Expression,
    uri: &Url,
    map: &SourceMap,
    refs: &mut HashMap<String, Vec<Location>>,
) {
    if let Some(name) = expr_name(expr) {
        refs.entry(name.to_string())
            .or_default()
            .push(byte_span_to_location(uri, &expr.span, map));
    }
}

/// Counts references to names in `aliases` within `expr` and adds their locations to `refs`.
///
/// Uses `uri` and `map` for source locations. Includes inline movement bodies.
fn count_alias_refs_in_expr(
    expr: &rotom::compiler::ast::Expression,
    uri: &Url,
    map: &SourceMap,
    refs: &mut HashMap<String, Vec<Location>>,
    aliases: &HashSet<String>,
) {
    match &expr.node {
        ExpressionKind::Identifier(name) | ExpressionKind::Label(name) => {
            if aliases.contains(name) {
                refs.entry(name.to_string())
                    .or_default()
                    .push(byte_span_to_location(uri, &expr.span, map));
            }
        }
        ExpressionKind::Prefix { id, .. } => count_alias_refs_in_expr(id, uri, map, refs, aliases),
        ExpressionKind::Infix { left, right, .. } => {
            count_alias_refs_in_expr(left, uri, map, refs, aliases);
            count_alias_refs_in_expr(right, uri, map, refs, aliases);
        }
        ExpressionKind::Call {
            function,
            args,
            destination,
        } => {
            count_alias_refs_in_expr(function, uri, map, refs, aliases);
            for arg in args {
                count_alias_refs_in_expr(arg, uri, map, refs, aliases);
            }
            if let Some(destination) = destination {
                count_alias_refs_in_expr(destination, uri, map, refs, aliases);
            }
        }
        ExpressionKind::InlineAction { body } => {
            for stmt in body {
                if let StatementKind::ScriptCommand { args, .. } = &stmt.node {
                    for arg in args {
                        count_alias_refs_in_expr(arg, uri, map, refs, aliases);
                    }
                }
            }
        }
        ExpressionKind::Number(_)
        | ExpressionKind::String(_)
        | ExpressionKind::ModuleRef { .. }
        | ExpressionKind::Error => {}
    }
}

fn expr_name(expr: &rotom::compiler::ast::Expression) -> Option<&str> {
    match &expr.node {
        ExpressionKind::Identifier(name) | ExpressionKind::Label(name) => Some(name),
        _ => None,
    }
}

fn emit_lenses(
    items: &[Statement],
    uri: &Url,
    map: &SourceMap,
    refs: &HashMap<String, Vec<Location>>,
    global_refs: Option<&HashMap<String, Vec<Location>>>,
    lenses: &mut Vec<CodeLens>,
) {
    for item in items {
        match &item.node {
            StatementKind::Function { headers, body, .. } => {
                let mut seen = HashSet::new();
                for header in headers {
                    if seen.insert(header.name.as_str()) {
                        let mut locations = refs.get(&header.name).cloned().unwrap_or_default();
                        if header.is_public()
                            && let Some(external) =
                                global_refs.and_then(|refs| refs.get(&header.name))
                        {
                            locations.extend(external.iter().cloned());
                        }
                        lenses.push(make_ref_lens(&item.span, map, uri, &locations));
                    }
                }
                emit_lenses(body, uri, map, refs, global_refs, lenses);
            }
            StatementKind::Action { name, body, .. } => {
                let locations = refs.get(name).map_or(&[] as &[_], |v| v.as_slice());
                lenses.push(make_ref_lens(&item.span, map, uri, locations));
                emit_lenses(body, uri, map, refs, global_refs, lenses);
            }
            StatementKind::AliasStatement { name, .. } | StatementKind::Label(name) => {
                let locations = refs.get(name).map_or(&[] as &[_], |v| v.as_slice());
                lenses.push(make_ref_lens(&item.span, map, uri, locations));
            }
            StatementKind::IfStatement {
                body, elseblock, ..
            } => {
                emit_lenses(body, uri, map, refs, global_refs, lenses);
                if let Some(else_b) = elseblock {
                    emit_lenses(else_b, uri, map, refs, global_refs, lenses);
                }
            }
            StatementKind::WhileStatement { body, .. } => {
                emit_lenses(body, uri, map, refs, global_refs, lenses);
            }
            StatementKind::MatchStatement { cases, default, .. } => {
                for case in cases {
                    emit_lenses(&case.body, uri, map, refs, global_refs, lenses);
                }
                if let Some(default) = default {
                    emit_lenses(default, uri, map, refs, global_refs, lenses);
                }
            }
            _ => {}
        }
    }
}

fn make_ref_lens(
    span: &std::ops::Range<usize>,
    map: &SourceMap,
    uri: &Url,
    locations: &[Location],
) -> CodeLens {
    let range = byte_span_to_range(map, span);
    CodeLens {
        range,
        command: Some(Command {
            title: format!(
                "{} reference{}",
                locations.len(),
                if locations.len() == 1 { "" } else { "s" }
            ),
            command: "editor.action.showReferences".to_string(),
            arguments: Some(vec![
                serde_json::json!(uri.as_str()),
                serde_json::json!(range.start),
                serde_json::json!(locations),
            ]),
        }),
        data: None,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        build_message_code_lens, compute_script_code_lens, is_message_archive_uri,
        is_rotom_script_uri,
    };
    use crate::message_refs::MessageRef;
    use std::path::PathBuf;
    use tower_lsp::lsp_types::Url;

    #[test]
    fn script_uri_only_matches_rotom_files() {
        let archive =
            Url::from_file_path("/tmp/project/expanded/textArchives/0199.json").expect("archive");
        let rotom = Url::from_file_path("/tmp/scripts/main.rotom").expect("rotom");
        assert!(!is_rotom_script_uri(&archive));
        assert!(is_rotom_script_uri(&rotom));
    }

    #[test]
    fn archive_uri_matches_known_layouts() {
        let dspre =
            Url::from_file_path("/tmp/project/expanded/textArchives/0199.json").expect("dspre uri");
        let decomp = Url::from_file_path("/tmp/project/res/text/0001.json").expect("decomp uri");
        let no = Url::from_file_path("/tmp/project/scripts/test.rotom").expect("script uri");
        assert!(is_message_archive_uri(&dspre));
        assert!(is_message_archive_uri(&decomp));
        assert!(!is_message_archive_uri(&no));
    }

    #[test]
    fn script_code_lens_counts_label_references() {
        let uri = Url::from_file_path("/tmp/test.rotom").expect("uri");
        let source = "script Main # 0:\n    Jump Helper\nHelper:\n    End\n";
        let lenses = compute_script_code_lens(source, &uri, None, None);
        assert!(!lenses.is_empty());
        assert!(lenses.iter().any(|l| {
            l.command
                .as_ref()
                .is_some_and(|c| c.title.contains("1 reference"))
        }));
    }

    #[test]
    fn script_code_lens_counts_alias_references_in_expressions() {
        let uri = Url::from_file_path("/tmp/test.rotom").expect("uri");
        let source = "script Main #1:\n    alias 0x8001 as VAR_COUNTER\n    while VAR_COUNTER < 10 do\n        AddVar VAR_COUNTER, 1\n    endwhile\n    End\n";
        let lenses = compute_script_code_lens(source, &uri, None, None);
        let alias_lens = lenses
            .iter()
            .find(|lens| lens.range.start.line == 1)
            .and_then(|lens| lens.command.as_ref())
            .expect("alias lens");
        assert_eq!(alias_lens.title, "2 references");
    }

    #[test]
    fn script_code_lens_counts_alias_references_in_call_destinations() {
        let uri = Url::from_file_path("/tmp/test.rotom").expect("uri");
        let source = "script Main #1:\n    alias 0x8001 as VAR_RESULT\n    alias Lookup(1).into(VAR_RESULT) as RESULT\n    End\n";
        let lenses = compute_script_code_lens(source, &uri, None, None);
        let alias_lens = lenses
            .iter()
            .find(|lens| lens.range.start.line == 1)
            .and_then(|lens| lens.command.as_ref())
            .expect("alias lens");
        assert_eq!(alias_lens.title, "1 reference");
        let locations: Vec<tower_lsp::lsp_types::Location> =
            serde_json::from_value(alias_lens.arguments.as_ref().expect("arguments")[2].clone())
                .expect("reference locations");
        assert_eq!(locations.len(), 1);
        assert_eq!(locations[0].range.start.line, 2);
        assert_eq!(locations[0].range.start.character, 25);
        assert_eq!(locations[0].range.end.character, 35);
    }

    #[test]
    fn script_code_lens_does_not_count_non_label_args_as_label_refs() {
        let uri = Url::from_file_path("/tmp/test.rotom").expect("uri");
        let source = "script Main #1:\nHelper:\n    SetVar Helper, 1\n    End\n";
        let lenses = compute_script_code_lens(source, &uri, None, None);
        let label_lens = lenses
            .iter()
            .find(|lens| lens.range.start.line == 1)
            .and_then(|lens| lens.command.as_ref())
            .expect("label lens");
        assert_eq!(label_lens.title, "0 references");
    }

    #[test]
    fn script_code_lens_counts_menu_targets() {
        let uri = Url::from_file_path("/tmp/test.rotom").expect("uri");
        let source = "script Main #1:\n    Menu(10 -> Helper).cancel(11 -> Cancel)\nHelper:\n    End\nCancel:\n    End\n";
        let lenses = compute_script_code_lens(source, &uri, None, None);
        let helper_lens = lenses
            .iter()
            .find(|lens| lens.range.start.line == 2)
            .and_then(|lens| lens.command.as_ref())
            .expect("label lens");
        assert_eq!(helper_lens.title, "1 reference");
        let cancel_lens = lenses
            .iter()
            .find(|lens| lens.range.start.line == 4)
            .and_then(|lens| lens.command.as_ref())
            .expect("cancel label lens");
        assert_eq!(cancel_lens.title, "1 reference");
    }

    #[test]
    fn builds_show_references_lenses() {
        let archive_uri =
            Url::from_file_path("/tmp/project/textArchives/0199.json").expect("archive uri");
        let lenses = build_message_code_lens(
            &archive_uri,
            vec![(
                12,
                vec![
                    MessageRef {
                        script_path: PathBuf::from("/tmp/project/scripts/a.rotom"),
                        line: 4,
                        command: "Message".to_string(),
                    },
                    MessageRef {
                        script_path: PathBuf::from("/tmp/project/scripts/b.rotom"),
                        line: 8,
                        command: "Message".to_string(),
                    },
                ],
            )],
        );
        assert_eq!(lenses.len(), 1);
        let command = lenses[0].command.as_ref().expect("command");
        assert_eq!(command.command, "editor.action.showReferences");
        assert_eq!(command.title, "2 references");
    }
}
