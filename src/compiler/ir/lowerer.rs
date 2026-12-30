//! AST to IR lowering
//!
//! The Lowerer transforms parsed AST into IR opcodes, handling:
//! - Control flow (if/else, while) → `CompareVarValue` + `JumpIf`
//! - Macro expansion with parameter substitution
//! - Default parameter application
//! - Symbol resolution (aliases, constants, labels)
//! - Autovar commands in conditions (commands with destVar that default to `VAR_RESULT`)

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use xxhash_rust::xxh3::xxh3_64;

use crate::ProjectContext;
use crate::autovar::{VAR_RESULT, autovar_call_parts, autovar_param_index};
use crate::compiler::analysis::{SymbolTable, SymbolType};
use crate::compiler::ast::{
    Expression, ExpressionKind, MatchCase, MenuConfig, MenuEntry, ScriptFile, ScriptHeader,
    Statement, StatementKind, format_string_segments,
};
use crate::compiler::diagnostic::{ParseResult, lowering_error, lowering_error_at};
use crate::compiler::token::TokenType;
use crate::compiler::{Lexer, Parser};
use crate::database::{Command, ComparisonOperator, DatabaseV2, ParamDef, ResolvedCommandShape};

use super::{Arg, FunctionHeader, IrAction, IrFunction, IrOpcode, OperandType, TopLevelItem};

/// Maximum depth for macro expansion to prevent infinite recursion
const MAX_MACRO_DEPTH: usize = 10;

/// Sentinel for a menu entry with no hover/alt text. Matches
/// `LIST_MENU_ENTRY_NO_ALT_TEXT` in pokeplatinum's `include/constants/scrcmd.h`
/// and the equivalent HGSS menu value.
const LIST_MENU_ENTRY_NO_ALT_TEXT: i32 = 0xff;

#[derive(Clone)]
pub struct Lowerer<'a> {
    label_counter: usize,
    output: Vec<IrOpcode>,
    /// Anonymous movement blocks waiting to be emitted after explicit items.
    inline_actions: Vec<IrAction>,
    global_symbols: &'a SymbolTable,
    active_aliases: HashMap<String, i32>,
    db: &'a DatabaseV2,
    constants: Option<&'a crate::database::ConstantDb>,
    break_targets: Vec<String>,
    project: Option<&'a ProjectContext>,
    global_script_dependencies: RefCell<HashMap<PathBuf, u64>>,
    /// [`uxie::Workspace::script_name`] of the script being compiled, used to resolve the
    /// text archive for string literal arguments.
    script_name: String,
    /// Whether the last menu started so far takes its texts from the script's own text
    /// archive instead of the shared menu texts. Also `true` before the first menu: entries
    /// there belong to a menu started in a block further down, which the games only do with
    /// the script's own texts.
    menu_uses_script_texts: bool,
}

impl<'a> Lowerer<'a> {
    /// Construct a lowerer without project-backed resources.
    pub fn new(symbols: &'a SymbolTable, db: &'a DatabaseV2) -> Self {
        Self {
            label_counter: 0,
            output: Vec::new(),
            inline_actions: Vec::new(),
            global_symbols: symbols,
            active_aliases: HashMap::new(),
            db,
            constants: None,
            break_targets: Vec::new(),
            project: None,
            global_script_dependencies: RefCell::new(HashMap::new()),
            script_name: String::new(),
            menu_uses_script_texts: true,
        }
    }

    /// Construct a lowerer with constants but without project-backed resources.
    pub fn with_constants(
        symbols: &'a SymbolTable,
        db: &'a DatabaseV2,
        constants: &'a crate::database::ConstantDb,
    ) -> Self {
        Self {
            label_counter: 0,
            output: Vec::new(),
            inline_actions: Vec::new(),
            global_symbols: symbols,
            active_aliases: HashMap::new(),
            db,
            constants: Some(constants),
            break_targets: Vec::new(),
            project: None,
            global_script_dependencies: RefCell::new(HashMap::new()),
            script_name: String::new(),
            menu_uses_script_texts: true,
        }
    }

    /// Construct a lowerer for a specific project file with full workspace context.
    ///
    /// `project` provides workspace messages and cross-file global script references.
    /// `file_constants` is the project's constants with this file's directives applied.
    /// `script_name` is the [`uxie::Workspace::script_name`] of the script being compiled
    /// (e.g. `"0003"` for DSPRE, `"scripts_acuity_cavern"` for pokeplatinum) and selects
    /// the text archive for string literal arguments.
    pub fn for_file(
        symbols: &'a SymbolTable,
        project: &'a ProjectContext,
        file_constants: &'a crate::database::ConstantDb,
        script_name: String,
    ) -> Self {
        Self {
            label_counter: 0,
            output: Vec::new(),
            inline_actions: Vec::new(),
            global_symbols: symbols,
            active_aliases: HashMap::new(),
            db: project.db(),
            constants: Some(file_constants),
            break_targets: Vec::new(),
            project: Some(project),
            global_script_dependencies: RefCell::new(HashMap::new()),
            script_name,
            menu_uses_script_texts: true,
        }
    }

    /// Take source dependencies discovered while resolving cross-file scripts.
    pub(crate) fn take_global_script_dependencies(&self) -> HashMap<PathBuf, u64> {
        std::mem::take(&mut *self.global_script_dependencies.borrow_mut())
    }

    fn new_label(&mut self, prefix: &str) -> String {
        self.label_counter += 1;
        format!(".{}_gen_{}", prefix, self.label_counter)
    }

    /// Lower a parsed file and append anonymous actions after all explicit items.
    pub fn lower_script_file(&mut self, scr_file: &ScriptFile) -> ParseResult<Vec<TopLevelItem>> {
        self.inline_actions.clear();
        let mut items = Vec::new();
        for item in &scr_file.items {
            match &item.node {
                StatementKind::AliasStatement { .. } => {
                    self.lower_statement(item)?;
                }
                StatementKind::Function { headers, body } => {
                    let instructions = self.lower_function(body)?;
                    items.push(TopLevelItem::Function(IrFunction {
                        headers: self.lower_headers(headers)?,
                        instructions,
                    }));
                }
                StatementKind::Action { name, body } => {
                    let instructions = self.lower_function(body)?;
                    items.push(TopLevelItem::Action(IrAction {
                        name: name.clone(),
                        instructions,
                    }));
                }
                _ => {}
            }
        }
        items.extend(self.inline_actions.drain(..).map(TopLevelItem::Action));
        Ok(items)
    }

    /// Split headers into one entry per jump-table slot, or one for a bare label.
    fn lower_headers(&self, headers: &[ScriptHeader]) -> ParseResult<Vec<FunctionHeader>> {
        let mut lowered = Vec::new();
        for header in headers {
            let slots =
                header.resolve_slots(|slot| self.resolve_arg(slot)?.value("a script slot"))?;
            let mut push = |id| {
                lowered.push(FunctionHeader {
                    name: header.name.clone(),
                    id,
                    is_public: header.is_public(),
                });
            };
            if slots.is_empty() {
                push(None);
            } else {
                slots.into_iter().map(Some).for_each(push);
            }
        }
        Ok(lowered)
    }

    pub fn lower_function(&mut self, body: &[Statement]) -> ParseResult<Vec<IrOpcode>> {
        self.output.clear();
        for stmt in body {
            self.lower_statement(stmt)?;
        }
        Ok(std::mem::take(&mut self.output))
    }

    fn lower_statement(&mut self, stmt: &Statement) -> ParseResult<()> {
        self.lower_statement_with_depth(stmt, 0)
    }

    #[allow(clippy::too_many_lines)]
    fn lower_statement_with_depth(
        &mut self,
        stmt: &Statement,
        macro_depth: usize,
    ) -> ParseResult<()> {
        match &stmt.node {
            StatementKind::IfStatement {
                condition,
                body,
                elseblock,
            } => {
                let label_end = self.new_label("end_if");
                let label_else = elseblock.as_ref().map(|_| self.new_label("else"));
                let jump_target = label_else.as_ref().unwrap_or(&label_end);

                self.lower_condition(condition, jump_target)?;
                for s in body {
                    self.lower_statement_with_depth(s, macro_depth)?;
                }

                if let (Some(else_b), Some(label_else)) = (elseblock, label_else) {
                    self.output.push(IrOpcode::Command {
                        name: "Jump".to_string(),
                        args: vec![Arg::Pointer(label_end.clone())],
                    });
                    self.output.push(IrOpcode::Label(label_else));
                    for s in else_b {
                        self.lower_statement_with_depth(s, macro_depth)?;
                    }
                }

                self.output.push(IrOpcode::Label(label_end));
            }
            StatementKind::WhileStatement { condition, body } => {
                let label_start = self.new_label("while_start");
                let label_end = self.new_label("while_end");
                self.break_targets.push(label_end.clone());
                self.output.push(IrOpcode::Label(label_start.clone()));
                self.lower_condition(condition, &label_end)?;
                for s in body {
                    self.lower_statement_with_depth(s, macro_depth)?;
                }
                self.output.push(IrOpcode::Command {
                    name: "Jump".to_string(),
                    args: vec![Arg::Pointer(label_start)],
                });
                self.output.push(IrOpcode::Label(label_end));
                self.break_targets.pop();
            }
            StatementKind::MatchStatement {
                subject,
                cases,
                default,
            } => {
                let effective_subject = self.lower_subject_to_effective_subject(subject)?;
                self.lower_match_with_per_case_optimization(
                    &effective_subject,
                    cases,
                    default.as_deref(),
                    macro_depth,
                )?;
            }
            StatementKind::Break => {
                let Some(target) = self.break_targets.last() else {
                    return Err(lowering_error(
                        "break statement outside of loop".to_string(),
                    ));
                };
                self.output.push(IrOpcode::Command {
                    name: "Jump".to_string(),
                    args: vec![Arg::Pointer(target.clone())],
                });
            }
            StatementKind::ScriptCommand { command, args } => {
                self.lower_command(command, args, macro_depth, &stmt.span)?;
            }

            StatementKind::Label(name) => self.output.push(IrOpcode::Label(name.clone())),
            StatementKind::Jump(target) => {
                if let ExpressionKind::Label(name) | ExpressionKind::Identifier(name) = &target.node
                {
                    self.output.push(IrOpcode::Command {
                        name: "Jump".to_string(),
                        args: vec![Arg::Pointer(name.clone())],
                    });
                }
            }
            StatementKind::Return => self.output.push(IrOpcode::Command {
                name: "Return".to_string(),
                args: vec![],
            }),
            StatementKind::End => self.output.push(IrOpcode::Command {
                name: "End".to_string(),
                args: vec![],
            }),
            StatementKind::EndMovement => self.output.push(IrOpcode::Command {
                name: "EndMovement".to_string(),
                args: vec![],
            }),
            StatementKind::AliasStatement { name, value, .. } => {
                let resolved = self.resolve_arg_to_int(value)?;
                self.active_aliases.insert(name.clone(), resolved);
            }
            StatementKind::MenuBuilder {
                is_global,
                entries,
                config,
            } => {
                self.lower_menu_builder(*is_global, entries, config, macro_depth)?;
            }

            _ => {}
        }
        Ok(())
    }

    /// Emits the autovar call in `subject` once and returns an expression for its result variable.
    ///
    /// Returns a copy of `subject` for other expressions, or an error if lowering fails.
    fn lower_subject_to_effective_subject(
        &mut self,
        subject: &Expression,
    ) -> ParseResult<Expression> {
        if let Some((function, args, result_var)) =
            autovar_call_parts(subject, self.db, |variable| {
                self.resolve_arg_to_int(variable).ok()
            })
        {
            self.lower_autovar_call(function, args, result_var, &subject.span)?;
            return Ok(Expression {
                node: ExpressionKind::Number(result_var),
                span: subject.span.clone(),
            });
        }

        Ok(subject.clone())
    }

    /// Detects a match case that is a single value whose body is exactly one
    /// `Call` or `Jump` to a named target.
    ///
    /// Returns the conditional command to emit (`CallIf` for `Call`, `JumpIf`
    /// for `Jump`) paired with the target name, or `None` when the case is not
    /// optimizable. Returning the command preserves the branch's call/jump
    /// semantics instead of collapsing both into a jump.
    fn can_optimize_case_to_gotoif_callif(
        case: &crate::compiler::ast::MatchCase,
    ) -> Option<(&'static str, String)> {
        if let [_value] = case.values.as_slice()
            && let [stmt] = case.body.as_slice()
        {
            match &stmt.node {
                StatementKind::ScriptCommand { command, args } => {
                    if command == "Call" {
                        if let Some(first_arg) = args.first() {
                            if let ExpressionKind::Identifier(name) | ExpressionKind::Label(name) =
                                &first_arg.node
                            {
                                Some(("CallIf", name.clone()))
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                }
                StatementKind::Jump(target) => {
                    if let ExpressionKind::Identifier(name) | ExpressionKind::Label(name) =
                        &target.node
                    {
                        Some(("JumpIf", name.clone()))
                    } else {
                        None
                    }
                }
                _ => None,
            }
        } else {
            None
        }
    }

    fn lower_match_with_per_case_optimization(
        &mut self,
        effective_subject: &Expression,
        cases: &[crate::compiler::ast::MatchCase],
        default: Option<&[Statement]>,
        macro_depth: usize,
    ) -> ParseResult<()> {
        let subject_val = self
            .resolve_arg(effective_subject)?
            .value("match subject")?;
        let label_end = self.new_label("end_match");
        let mut need_end_label = false;

        for (i, case) in cases.iter().enumerate() {
            if let Some((cond_cmd, call_target)) = Self::can_optimize_case_to_gotoif_callif(case) {
                let case_value = self
                    .resolve_arg(&case.values[0])?
                    .value("match case value")?;
                self.output.push(IrOpcode::Command {
                    name: "CompareVarValue".to_string(),
                    args: vec![Arg::Value(subject_val), Arg::Value(case_value)],
                });
                self.output.push(IrOpcode::Command {
                    name: cond_cmd.to_string(),
                    args: vec![
                        Arg::Value(ComparisonOperator::Equal as i32),
                        Arg::Pointer(call_target),
                    ],
                });
            } else {
                need_end_label = true;
                let label_next = if i + 1 < cases.len() {
                    self.new_label("match_next")
                } else if default.is_some() {
                    self.new_label("match_default")
                } else {
                    label_end.clone()
                };

                let label_body = self.new_label("match_case");

                for (vi, value) in case.values.iter().enumerate() {
                    let is_last_value = vi + 1 >= case.values.len();
                    let jump_target = if is_last_value {
                        &label_next
                    } else {
                        &label_body
                    };

                    let condition = Expression {
                        node: ExpressionKind::Infix {
                            left: Box::new(effective_subject.clone()),
                            operator: TokenType::Equal,
                            right: Box::new(value.clone()),
                        },
                        span: value.span.clone(),
                    };

                    if is_last_value {
                        self.lower_condition(&condition, jump_target)?;
                    } else {
                        self.lower_condition_non_inverted(&condition, jump_target)?;
                    }
                }

                self.output.push(IrOpcode::Label(label_body));
                for s in &case.body {
                    self.lower_statement_with_depth(s, macro_depth)?;
                }
                self.output.push(IrOpcode::Command {
                    name: "Jump".to_string(),
                    args: vec![Arg::Pointer(label_end.clone())],
                });

                if i + 1 < cases.len() || default.is_some() {
                    self.output.push(IrOpcode::Label(label_next));
                }
            }
        }

        if let Some(default_body) = default {
            need_end_label = true;
            for s in default_body {
                self.lower_statement_with_depth(s, macro_depth)?;
            }
        }

        if need_end_label {
            self.output.push(IrOpcode::Label(label_end));
        }
        Ok(())
    }

    /// Lower a `Menu(...)` / `MenuGlobal(...)` builder to the family-specific
    /// init/add/show command sequence, close any message window owned by the
    /// builder, then synthesize a `match VAR_RESULT` dispatch (with an
    /// `else: Jump <cancel>` when `.cancel(target)` is set) and lower it via the
    /// normal match path.
    #[allow(clippy::too_many_lines)]
    fn lower_menu_builder(
        &mut self,
        is_global: bool,
        entries: &[MenuEntry],
        config: &MenuConfig,
        macro_depth: usize,
    ) -> ParseResult<()> {
        let family = self.db.game_family().unwrap_or(uxie::GameFamily::Platinum);
        let is_platinum = family == uxie::GameFamily::Platinum;
        let is_dp_or_pt = matches!(family, uxie::GameFamily::Platinum | uxie::GameFamily::DP);

        // Diamond/Pearl and Platinum have separate normal and list menu paths.
        // The HGSS builder always uses its touch/list menu path. Configuration
        // validation (game-specific method combos, cursor/width/columns ranges,
        // divisibility) is performed in `Analyzer::validate_menu_builder`, which
        // always runs before lowering and has the game family + precise spans.
        let has_hover = entries.iter().any(|e| e.hover.is_some());
        let is_list =
            is_dp_or_pt && (has_hover || config.scrollable == Some(true) || config.width.is_some());

        let (x, y) = match &config.position {
            Some((x, y)) => (self.resolve_arg_to_int(x)?, self.resolve_arg_to_int(y)?),
            None => (1, 1),
        };
        let cursor = match &config.cursor {
            Some(c) => self.resolve_arg_to_int(c)?,
            None => 0,
        };
        // `.cancel(target)` opts into B-exit (canExitWithB = TRUE); otherwise the
        // player must pick an entry.
        let cancel_enabled = config.cancel.is_some();

        // String literals for entry labels/hover route to the global menu-entry
        // archive for `MenuGlobal`, or the script's local archive for `Menu`.
        // `msg_archive_for_command` resolves the global archive for the
        // family's add-entry command (`AddMenuEntryImm` on D/P and Pt,
        // `MenuItemAdd` on HGSS).
        let entry_archive = if is_global {
            let key = if is_dp_or_pt {
                "AddMenuEntryImm"
            } else {
                "MenuItemAdd"
            };
            self.msg_archive_for_command(key)
        } else {
            None
        };

        // 1. Prompt. Hover text needs an open message window, but an empty
        //    synthetic message would unnecessarily consume a local archive slot.
        if let Some(prompt) = &config.prompt {
            let prompt_arg = self.resolve_arg_with_archive(prompt, None, false)?;
            self.output.push(IrOpcode::Command {
                name: "Message".to_string(),
                args: vec![prompt_arg],
            });
        } else if has_hover {
            self.output.push(IrOpcode::Command {
                name: "OpenMessage".to_string(),
                args: vec![],
            });
        }

        // 2. Init.
        let init_cmd = if is_dp_or_pt {
            match (is_global, is_list) {
                (false, false) => "InitLocalTextMenu",
                (true, false) => "InitGlobalTextMenu",
                (false, true) => "InitLocalTextListMenu",
                (true, true) => "InitGlobalTextListMenu",
            }
        } else if is_global {
            "MenuInitStdGmm"
        } else {
            "MenuInit"
        };
        self.output.push(IrOpcode::Command {
            name: init_cmd.to_string(),
            args: vec![
                Arg::Value(x),
                Arg::Value(y),
                Arg::Value(cursor),
                Arg::Value(i32::from(cancel_enabled)),
                Arg::Value(VAR_RESULT),
            ],
        });

        // 3. Anchor (Platinum only; left is the engine default).
        if is_platinum && config.anchor == Some(true) {
            self.output.push(IrOpcode::Command {
                name: "SetMenuXOriginSide".to_string(),
                args: vec![Arg::Value(1)],
            });
        }

        // 4. Entries.
        for (i, entry) in entries.iter().enumerate() {
            let label_arg = self.resolve_arg_with_archive(&entry.label, entry_archive, false)?;
            // D/P and Platinum narrow resolved list text IDs to u8. Values at
            // 0x4000 and above are runtime variable IDs, not literal text IDs.
            if is_dp_or_pt
                && is_list
                && matches!(&label_arg, Arg::Value(value) if !((0..=0xff).contains(value) || (0x4000..=0xffff).contains(value)))
            {
                return Err(lowering_error_at(
                    entry.label.span.clone(),
                    "Diamond/Pearl and Platinum menu text IDs must fit in u8".to_string(),
                ));
            }
            if is_dp_or_pt && is_list {
                let hover_arg = match &entry.hover {
                    Some(h) => {
                        let arg = self.resolve_arg_with_archive(h, entry_archive, false)?;
                        if arg == Arg::Value(LIST_MENU_ENTRY_NO_ALT_TEXT) {
                            return Err(lowering_error_at(
                                h.span.clone(),
                                "menu hover text cannot use reserved message ID 255".to_string(),
                            ));
                        }
                        if matches!(&arg, Arg::Value(value) if !((0..=0xff).contains(value) || (0x4000..=0xffff).contains(value)))
                        {
                            return Err(lowering_error_at(
                                h.span.clone(),
                                "Diamond/Pearl and Platinum menu text IDs must fit in u8"
                                    .to_string(),
                            ));
                        }
                        arg
                    }
                    None => Arg::Value(LIST_MENU_ENTRY_NO_ALT_TEXT),
                };
                self.output.push(IrOpcode::Command {
                    name: "AddListMenuEntry".to_string(),
                    args: vec![label_arg, hover_arg, Arg::Value(i as i32)],
                });
            } else if is_dp_or_pt {
                self.output.push(IrOpcode::Command {
                    name: "AddMenuEntryImm".to_string(),
                    args: vec![label_arg, Arg::Value(i as i32)],
                });
            } else {
                let hover_arg = match &entry.hover {
                    Some(h) => {
                        let arg = self.resolve_arg_with_archive(h, entry_archive, false)?;
                        if arg == Arg::Value(LIST_MENU_ENTRY_NO_ALT_TEXT) {
                            return Err(lowering_error_at(
                                h.span.clone(),
                                "menu hover text cannot use reserved message ID 255".to_string(),
                            ));
                        }
                        arg
                    }
                    None => Arg::Value(LIST_MENU_ENTRY_NO_ALT_TEXT),
                };
                self.output.push(IrOpcode::Command {
                    name: "MenuItemAdd".to_string(),
                    args: vec![label_arg, hover_arg, Arg::Value(i as i32)],
                });
            }
        }

        // 5. Show.
        if is_dp_or_pt && is_list {
            match &config.width {
                Some(w) => {
                    let wv = self.resolve_arg_to_int(w)?;
                    self.output.push(IrOpcode::Command {
                        name: "ShowListMenuSetWidth".to_string(),
                        args: vec![Arg::Value(wv)],
                    });
                }
                None => {
                    self.output.push(IrOpcode::Command {
                        name: "ShowListMenu".to_string(),
                        args: vec![],
                    });
                }
            }
        } else if is_dp_or_pt {
            match &config.columns {
                Some(c) => {
                    let cv = self.resolve_arg_to_int(c)?;
                    self.output.push(IrOpcode::Command {
                        name: "ShowMenuMultiColumn".to_string(),
                        args: vec![Arg::Value(cv)],
                    });
                }
                None => {
                    self.output.push(IrOpcode::Command {
                        name: "ShowMenu".to_string(),
                        args: vec![],
                    });
                }
            }
        } else {
            self.output.push(IrOpcode::Command {
                name: "MenuExec".to_string(),
                args: vec![],
            });
        }

        // 6. The prompt/hover window belongs to the builder. Close it before a
        //    handler can launch an application that tears down the field map;
        //    otherwise the script manager keeps a stale "window open" flag.
        if config.prompt.is_some() || has_hover {
            self.output.push(IrOpcode::Command {
                name: "CloseMessage".to_string(),
                args: vec![],
            });
        }

        // 7. Dispatch: synthesize `match VAR_RESULT with case i: Jump target_i
        //    else: Jump cancel`. The match optimizer emits the per-family
        //    `CompareVarValue` + `JumpIf EQUAL` chain; the `else` catches the
        //    B-press sentinel (MENU_CANCEL = -2 / 0xFFFE). With no `.cancel`,
        //    there is no `else` and B-exit is disabled, so the chain always
        //    matches a selected entry.
        let subject = Expression {
            node: ExpressionKind::Number(VAR_RESULT),
            span: 0..0,
        };
        let cases: Vec<MatchCase> = entries
            .iter()
            .enumerate()
            .map(|(i, entry)| MatchCase {
                values: vec![Expression {
                    node: ExpressionKind::Number(i as i32),
                    span: entry.target.span.clone(),
                }],
                body: vec![Statement {
                    node: StatementKind::Jump(entry.target.clone()),
                    span: entry.target.span.clone(),
                }],
                span: entry.target.span.clone(),
            })
            .collect();
        let default = config.cancel.as_ref().map(|cancel| {
            vec![Statement {
                node: StatementKind::Jump(cancel.clone()),
                span: cancel.span.clone(),
            }]
        });
        self.lower_match_with_per_case_optimization(
            &subject,
            &cases,
            default.as_deref(),
            macro_depth,
        )?;

        Ok(())
    }

    /// Lowers `command` with `args` and appends its instructions to the output.
    ///
    /// Inline actions become labels; autovar calls become their chosen result variables. Default: `VAR_RESULT`
    /// Macros preserve calls until their concrete commands are lowered.
    /// Autovar arguments in a concrete command cannot share a result variable.
    /// `macro_depth` tracks nested macro expansion; `source_span` locates errors.
    /// Returns an error if the command cannot be lowered.
    fn lower_command(
        &mut self,
        command: &str,
        args: &[Expression],
        macro_depth: usize,
        source_span: &std::ops::Range<usize>,
    ) -> ParseResult<()> {
        let cmd = self.db.get_command(command)?;
        let mut result_variables = HashSet::new();
        for arg in args {
            // Macro arguments are checked when their concrete consumers are lowered.
            if !cmd.is_macro()
                && let Some((_, _, variable)) = autovar_call_parts(arg, self.db, |variable| {
                    self.resolve_arg_to_int(variable).ok()
                })
                && !result_variables.insert(variable)
            {
                return Err(lowering_error_at(
                    arg.span.clone(),
                    format!(
                        "Multiple autovar calls in one command would overwrite result variable {variable:#06X}"
                    ),
                ));
            }
        }

        let lowered_args = if args.iter().any(|arg| {
            matches!(arg.node, ExpressionKind::InlineAction { .. })
                || (!cmd.is_macro()
                    && autovar_call_parts(arg, self.db, |variable| {
                        self.resolve_arg_to_int(variable).ok()
                    })
                    .is_some())
        }) {
            let mut rewritten = Vec::with_capacity(args.len());
            for arg in args {
                if let ExpressionKind::InlineAction { body } = &arg.node {
                    let name = loop {
                        self.label_counter += 1;
                        let candidate = format!("__inline_action_gen_{}", self.label_counter);
                        if self.global_symbols.resolve(&candidate).is_none()
                            && self
                                .inline_actions
                                .iter()
                                .all(|action| action.name != candidate)
                        {
                            break candidate;
                        }
                    };

                    let parent_output = std::mem::take(&mut self.output);
                    let instructions = self.lower_function(body);
                    self.output = parent_output;
                    self.inline_actions.push(IrAction {
                        name: name.clone(),
                        instructions: instructions?,
                    });
                    rewritten.push(Expression {
                        node: ExpressionKind::Label(name),
                        span: arg.span.clone(),
                    });
                } else if !cmd.is_macro()
                    && let Some(var_result) = self.lower_operand_if_call(arg)?
                {
                    rewritten.push(Expression {
                        node: ExpressionKind::Number(var_result),
                        span: arg.span.clone(),
                    });
                } else {
                    rewritten.push(arg.clone());
                }
            }
            Some(rewritten)
        } else {
            None
        };
        let args = lowered_args.as_deref().unwrap_or(args);

        if cmd.is_macro() {
            return self.expand_macro(command, args, macro_depth, source_span);
        }

        if let Some(uses_script_texts) = uxie::Workspace::menu_uses_script_texts(command) {
            self.menu_uses_script_texts = uses_script_texts;
        }

        let materialized_args = self.materialize_command_args(command, cmd, args)?;
        let resolved_args =
            self.resolve_args_for_command(command, &cmd.params, &materialized_args)?;
        self.output.push(IrOpcode::Command {
            name: command.to_string(),
            args: resolved_args,
        });
        Ok(())
    }

    /// Pick which param list this call should use before defaults or `emit_args` run.
    fn select_command_shape<'b>(
        &self,
        cmd: &'b Command,
        args: &[Expression],
    ) -> ResolvedCommandShape<'b> {
        let first_arg_u8 = args
            .first()
            .and_then(|arg| self.resolve_arg_to_int(arg).ok())
            .and_then(|value| u8::try_from(value).ok());

        cmd.resolve_source_call_shape(first_arg_u8, |condition, params| {
            self.evaluate_condition_with_arg_count(condition, args, params)
                .unwrap_or(false)
        })
    }

    /// Build the final arg list lowering will emit for a command.
    ///
    /// Order:
    /// 1. pick a call shape
    /// 2. apply defaults to that shape
    /// 3. if the shape defines `emit_args`, rewrite those args
    fn materialize_command_args(
        &self,
        command: &str,
        cmd: &Command,
        args: &[Expression],
    ) -> ParseResult<Vec<Expression>> {
        let shape = self.select_command_shape(cmd, args);
        let source_args = Self::apply_defaults_to_params(command, shape.params, args)?;
        Self::apply_emit_args(shape, &source_args)
    }

    fn apply_defaults_to_params(
        command: &str,
        params: &[ParamDef],
        args: &[Expression],
    ) -> ParseResult<Vec<Expression>> {
        let param_count = params.len();

        if args.len() > param_count {
            return Err(lowering_error(format!(
                "Command '{}' takes at most {} arguments, but got {}",
                command,
                param_count,
                args.len()
            )));
        }

        let mut required_indices: Vec<usize> = Vec::new();
        let mut optional_indices: Vec<usize> = Vec::new();

        for (i, p) in params.iter().enumerate() {
            if p.default.is_none() && !p.optional {
                required_indices.push(i);
            } else {
                optional_indices.push(i);
            }
        }

        let required_count = required_indices.len();

        if args.len() < required_count {
            return Err(lowering_error(format!(
                "Command '{}' requires {} arguments, but got {}",
                command,
                required_count,
                args.len()
            )));
        }

        if args.len() > param_count {
            return Err(lowering_error(format!(
                "Command '{}' takes at most {} arguments, but got {}",
                command,
                param_count,
                args.len()
            )));
        }

        let has_optional_before_required = optional_indices
            .iter()
            .any(|&opt_idx| required_indices.iter().any(|&req_idx| opt_idx < req_idx));

        let mut result: Vec<Option<Expression>> = vec![None; param_count];

        if has_optional_before_required && args.len() < param_count {
            for (arg_idx, &param_idx) in required_indices.iter().enumerate() {
                if arg_idx < args.len() {
                    result[param_idx] = Some(args[arg_idx].clone());
                }
            }

            let args_for_optionals = args.len().saturating_sub(required_count);
            for (opt_num, &param_idx) in optional_indices.iter().enumerate() {
                if opt_num < args_for_optionals {
                    let arg_idx = required_count + opt_num;
                    if arg_idx < args.len() {
                        result[param_idx] = Some(args[arg_idx].clone());
                    }
                }
            }
        } else {
            for (i, arg) in args.iter().enumerate() {
                result[i] = Some(arg.clone());
            }
        }

        for (i, param) in params.iter().enumerate() {
            if result[i].is_none() {
                if let Some(default_str) = &param.default {
                    let substituted =
                        Self::substitute_default_params_sparse(default_str, params, &result[..i])?;
                    let lexer = Lexer::new(&substituted);
                    let mut parser = Parser::new(lexer);
                    let expr = parser.parse_expression(crate::compiler::ast::Precedence::Lowest)?;
                    result[i] = Some(expr);
                } else if param.optional {
                    break;
                } else {
                    return Err(lowering_error(format!(
                        "Command '{}' missing required argument '{}' at position {}",
                        command, param.name, i
                    )));
                }
            }
        }

        Ok(result.into_iter().flatten().collect())
    }

    /// Rewrite the chosen args with `emit_args`.
    ///
    /// The expressions run after `$param` substitution on the already-defaulted args. If there is
    /// no rewrite, the args are used as-is.
    fn apply_emit_args(
        shape: ResolvedCommandShape<'_>,
        source_args: &[Expression],
    ) -> ParseResult<Vec<Expression>> {
        let Some(emit_args) = shape.emit_args else {
            return Ok(source_args.to_vec());
        };

        let mut param_map: HashMap<String, String> = HashMap::new();
        for (param, arg) in shape.params.iter().zip(source_args.iter()) {
            param_map.insert(
                param.name.clone(),
                arg.to_macro_arg_source().map_err(lowering_error)?,
            );
        }

        let mut rewritten = Vec::with_capacity(emit_args.len());
        for expr in emit_args {
            let substituted = Self::substitute_params(expr, &param_map);
            rewritten.push(Self::parse_expression_text(&substituted)?);
        }

        Ok(rewritten)
    }

    fn expand_macro(
        &mut self,
        macro_name: &str,
        args: &[Expression],
        depth: usize,
        source_span: &std::ops::Range<usize>,
    ) -> ParseResult<()> {
        if depth > MAX_MACRO_DEPTH {
            return Err(lowering_error(format!(
                "Macro expansion depth exceeded (max {}) while expanding '{}'. Possible infinite recursion.",
                MAX_MACRO_DEPTH, macro_name
            )));
        }

        let cmd = self.db.get_command(macro_name)?;
        let shape = self.select_command_shape(cmd, args);
        let params = shape.params;

        let args_with_defaults = Self::apply_defaults_to_params(macro_name, params, args)?;

        if args_with_defaults.len() > params.len() {
            return Err(lowering_error(format!(
                "Macro '{}' expects at most {} arguments, got {}",
                macro_name,
                params.len(),
                args_with_defaults.len()
            )));
        }

        let expansion = shape.macro_expansion.ok_or_else(|| {
            lowering_error(format!(
                "Macro '{}' has no expansion defined (and no matching variant)",
                macro_name
            ))
        })?;

        let mut param_map: HashMap<String, String> = HashMap::new();
        for (param, arg) in params.iter().zip(args_with_defaults.iter()) {
            let formatted = arg.to_macro_arg_source().map_err(lowering_error)?;
            param_map.insert(param.name.clone(), formatted);
        }

        for line in expansion {
            let substituted = Self::substitute_params(line, &param_map);
            let parsed_stmt = Self::parse_expansion_line(&substituted)
                .map_err(|error| error.with_lowering_span(source_span.clone()))?;
            self.lower_statement_with_depth(&parsed_stmt, depth + 1)
                .map_err(|error| error.with_lowering_span(source_span.clone()))?;
        }

        Ok(())
    }

    /// Evaluates `condition` using `args` and parameter names from `params`.
    ///
    /// Returns whether the condition is true, or an error.
    /// Autovar calls count as their chosen result variable without being emitted here.
    fn evaluate_condition_with_arg_count(
        &self,
        condition: &str,
        args: &[Expression],
        params: &[ParamDef],
    ) -> ParseResult<bool> {
        crate::compiler::macro_condition::evaluate_macro_variant_condition(
            condition,
            args,
            params,
            |expr| {
                autovar_call_parts(expr, self.db, |variable| {
                    self.resolve_arg_to_int(variable).ok()
                })
                .map(|(_, _, variable)| variable)
                .or_else(|| self.resolve_arg_to_int(expr).ok())
            },
            |name| {
                if let Some(cond) = ComparisonOperator::parse(name) {
                    return Some(i64::from(cond as i32));
                }
                if let Some(&val) = self.active_aliases.get(name) {
                    return Some(i64::from(val));
                }
                if let Some(SymbolType::Constant(val)) = self.global_symbols.resolve(name) {
                    return Some(i64::from(*val));
                }
                if let Some(SymbolType::Variable(val)) = self.global_symbols.resolve(name) {
                    return Some(i64::from(*val));
                }
                if let Some(db) = self.constants
                    && let Some(val) = db.get(name)
                {
                    return Some(i64::from(val));
                }
                None
            },
        )
        .map_err(|_| {
            lowering_error(format!(
                "Failed to evaluate macro condition '{}'",
                condition
            ))
        })
    }

    /// Resolve a macro argument expression to an integer.
    fn resolve_arg_to_int(&self, expr: &Expression) -> ParseResult<i32> {
        match &expr.node {
            ExpressionKind::Number(n) => Ok(*n),
            ExpressionKind::Identifier(name) => {
                if let Some(&val) = self.active_aliases.get(name) {
                    return Ok(val);
                }
                if let Some(SymbolType::Constant(val)) = self.global_symbols.resolve(name) {
                    return Ok(*val);
                } else if let Some(SymbolType::Variable(val)) = self.global_symbols.resolve(name) {
                    return Ok(*val);
                }

                if let Some(db) = self.constants
                    && let Some(val) = db.get(name)
                {
                    return Ok(val);
                }

                Err(lowering_error_at(
                    expr.span.clone(),
                    format!(
                        "Could not resolve '{}' to an integer for macro condition",
                        name
                    ),
                ))
            }
            ExpressionKind::Prefix { operator, id } => {
                let val = self.resolve_arg_to_int(id)?;
                match operator {
                    TokenType::Minus => Ok(-val),
                    TokenType::Plus => Ok(val),
                    _ => Err(lowering_error_at(
                        expr.span.clone(),
                        format!(
                            "Unsupported prefix operator {:?} in macro condition",
                            operator
                        ),
                    )),
                }
            }
            ExpressionKind::Infix {
                left,
                operator,
                right,
            } => {
                let left = self.resolve_arg_to_int(left)?;
                let right = self.resolve_arg_to_int(right)?;
                match operator {
                    TokenType::Plus => left.checked_add(right).ok_or_else(|| {
                        lowering_error_at(
                            expr.span.clone(),
                            format!(
                                "Integer overflow while evaluating macro expression: {} + {}",
                                left, right
                            ),
                        )
                    }),
                    TokenType::Minus => left.checked_sub(right).ok_or_else(|| {
                        lowering_error_at(
                            expr.span.clone(),
                            format!(
                                "Integer overflow while evaluating macro expression: {} - {}",
                                left, right
                            ),
                        )
                    }),
                    TokenType::Mul => left.checked_mul(right).ok_or_else(|| {
                        lowering_error_at(
                            expr.span.clone(),
                            format!(
                                "Integer overflow while evaluating macro expression: {} * {}",
                                left, right
                            ),
                        )
                    }),
                    _ => Err(lowering_error_at(
                        expr.span.clone(),
                        format!(
                            "Unsupported infix operator {:?} in macro condition",
                            operator
                        ),
                    )),
                }
            }
            _ => Err(lowering_error_at(
                expr.span.clone(),
                format!(
                    "Unsupported argument type for macro condition: {:?}",
                    expr.node
                ),
            )),
        }
    }

    /// Returns the name expression and arguments for a known command call in `expr`.
    ///
    /// Returns `None` if it is not a call to a known command.
    /// Does not check whether the command supports autovar or generate any commands.
    fn command_call_parts<'b>(
        &self,
        expr: &'b Expression,
    ) -> Option<(&'b Expression, &'b [Expression])> {
        match &expr.node {
            ExpressionKind::Call { function, args, .. } if matches!(&function.node, ExpressionKind::Identifier(name) if self.db.get_command(name).is_ok()) => {
                Some((function.as_ref(), args.as_slice()))
            }
            _ => None,
        }
    }

    fn substitute_params(line: &str, param_map: &HashMap<String, String>) -> String {
        let mut result = line.to_string();
        for (name, value) in param_map {
            result = result.replace(&format!("${}", name), value);
        }
        result
    }

    fn substitute_default_params(
        default_str: &str,
        params: &[ParamDef],
        resolved_args: &[Expression],
    ) -> ParseResult<String> {
        let sparse_args: Vec<Option<Expression>> =
            resolved_args.iter().cloned().map(Some).collect();
        Self::substitute_default_params_sparse(default_str, params, &sparse_args)
    }

    fn substitute_default_params_sparse(
        default_str: &str,
        params: &[ParamDef],
        resolved_args: &[Option<Expression>],
    ) -> ParseResult<String> {
        let mut result = default_str.to_string();

        for (i, param) in params.iter().enumerate() {
            let placeholder = format!("${}", param.name);
            if result.contains(&placeholder)
                && let Some(arg) = resolved_args.get(i).and_then(|arg| arg.as_ref())
            {
                let formatted = arg.to_macro_arg_source().map_err(lowering_error)?;
                result = result.replace(&placeholder, &formatted);
            }
        }

        Ok(result)
    }

    /// Parse one expression with the normal Rotom parser.
    ///
    /// Defaults and `emit_args` use this so they follow the same expression rules as source code.
    fn parse_expression_text(expr: &str) -> ParseResult<Expression> {
        let expr_with_newline = format!("{}\n", expr.trim());
        let lexer = Lexer::new(&expr_with_newline);
        let mut parser = Parser::new(lexer);
        parser.parse_expression(crate::compiler::ast::Precedence::Lowest)
    }

    fn parse_expansion_line(line: &str) -> ParseResult<Statement> {
        if line.trim().is_empty() {
            return Err(lowering_error(
                "Macro expansion produced empty line".to_string(),
            ));
        }

        let line_with_newline = format!("{}\n", line.trim());

        let lexer = Lexer::new(&line_with_newline);
        let mut parser = Parser::new(lexer);

        parser.parse_statement().map_err(|e| {
            lowering_error(format!("Failed to parse macro expansion '{}': {}", line, e))
        })
    }

    fn lower_condition(&mut self, expr: &Expression, target_label: &str) -> ParseResult<()> {
        self.lower_condition_inner(expr, target_label, true)
    }

    fn lower_condition_non_inverted(
        &mut self,
        expr: &Expression,
        target_label: &str,
    ) -> ParseResult<()> {
        self.lower_condition_inner(expr, target_label, false)
    }

    /// Lowers `expr` to a conditional jump to `target_label`.
    ///
    /// When `invert` is true, it jumps if the condition is false; otherwise, if it is true.
    /// Appends instructions and returns an error if lowering fails.
    #[allow(clippy::too_many_lines)]
    fn lower_condition_inner(
        &mut self,
        expr: &Expression,
        target_label: &str,
        invert: bool,
    ) -> ParseResult<()> {
        if let ExpressionKind::Prefix {
            operator: TokenType::Not,
            id,
        } = &expr.node
        {
            return self.lower_condition_inner(id, target_label, !invert);
        }

        if let Some((function, args, result_var)) = autovar_call_parts(expr, self.db, |variable| {
            self.resolve_arg_to_int(variable).ok()
        }) {
            self.lower_autovar_call(function, args, result_var, &expr.span)?;
            self.output.push(IrOpcode::Command {
                name: "CompareVarValue".to_string(),
                args: vec![Arg::Value(result_var), Arg::Value(0)],
            });
            let cond = if invert {
                ComparisonOperator::Equal
            } else {
                ComparisonOperator::Different
            };
            self.output.push(IrOpcode::Command {
                name: "JumpIf".to_string(),
                args: vec![
                    Arg::Value(cond as i32),
                    Arg::Pointer(target_label.to_string()),
                ],
            });
            return Ok(());
        }

        if let ExpressionKind::Infix {
            left,
            operator: TokenType::Or,
            right,
        } = &expr.node
        {
            if invert {
                // `!(left || right)` is true only when both operands are false.
                // A true left operand skips the right-hand check.
                let right_label = self.new_label("or_right");
                self.lower_condition_inner(left, &right_label, false)?;
                self.lower_condition_inner(right, target_label, true)?;
                self.output.push(IrOpcode::Label(right_label));
            } else {
                self.lower_condition_inner(left, target_label, false)?;
                self.lower_condition_inner(right, target_label, false)?;
            }
            return Ok(());
        }

        if let ExpressionKind::Infix {
            left,
            operator: TokenType::And,
            right,
        } = &expr.node
        {
            if invert {
                self.lower_condition_inner(left, target_label, true)?;
                self.lower_condition_inner(right, target_label, true)?;
            } else {
                // `left && right` needs to skip the right-hand check when left is false.
                let right_label = self.new_label("and_right");
                self.lower_condition_inner(left, &right_label, true)?;
                self.lower_condition_inner(right, target_label, false)?;
                self.output.push(IrOpcode::Label(right_label));
            }
            return Ok(());
        }

        if let ExpressionKind::Infix {
            left,
            operator,
            right,
        } = &expr.node
        {
            if let (Some((_, _, left_var)), Some((_, _, right_var))) = (
                autovar_call_parts(left, self.db, |variable| {
                    self.resolve_arg_to_int(variable).ok()
                }),
                autovar_call_parts(right, self.db, |variable| {
                    self.resolve_arg_to_int(variable).ok()
                }),
            ) && left_var == right_var
            {
                return Err(lowering_error_at(
                    expr.span.clone(),
                    format!(
                        "Multiple autovar calls in one comparison would overwrite result variable {left_var:#06X}"
                    ),
                ));
            }

            let left_type = self.lower_operand_if_call(left)?;
            let right_type = self.lower_operand_if_call(right)?;

            let (left_type, left_val) = self.analyze_operand_after_call(left, left_type)?;
            let (right_type, right_val) = self.analyze_operand_after_call(right, right_type)?;
            let (final_left, final_right, swapped) = match (&left_type, &right_type) {
                (OperandType::Value, OperandType::Variable) => (right_val, left_val, true),
                _ => (left_val, right_val, false),
            };
            let cmd_name =
                if left_type == OperandType::Variable && right_type == OperandType::Variable {
                    "CompareVars"
                } else {
                    "CompareVarValue"
                };
            self.output.push(IrOpcode::Command {
                name: cmd_name.to_string(),
                args: vec![Arg::Value(final_left), Arg::Value(final_right)],
            });
            let cond = if invert {
                Self::get_inverted_condition(operator, swapped)
            } else {
                Self::get_condition(operator, swapped)
            };
            self.output.push(IrOpcode::Command {
                name: "JumpIf".to_string(),
                args: vec![
                    Arg::Value(cond as i32),
                    Arg::Pointer(target_label.to_string()),
                ],
            });
            Ok(())
        } else if let Some(flag_id) = self.flag_id_of(expr) {
            // Bare flag constant: `CheckFlag` updates the shared condition table
            // (1 = set, 0 = unset), then `JumpIf` branches on it.
            self.output.push(IrOpcode::Command {
                name: "CheckFlag".to_string(),
                args: vec![Arg::Value(flag_id)],
            });
            let cond = i32::from(!invert);
            self.output.push(IrOpcode::Command {
                name: "JumpIf".to_string(),
                args: vec![Arg::Value(cond), Arg::Pointer(target_label.to_string())],
            });
            Ok(())
        } else if let Ok((OperandType::Variable, var_id)) = self.analyze_operand(expr) {
            self.output.push(IrOpcode::Command {
                name: "CompareVarValue".to_string(),
                args: vec![Arg::Value(var_id), Arg::Value(0)],
            });
            let cond = if invert {
                ComparisonOperator::Equal
            } else {
                ComparisonOperator::Different
            };
            self.output.push(IrOpcode::Command {
                name: "JumpIf".to_string(),
                args: vec![
                    Arg::Value(cond as i32),
                    Arg::Pointer(target_label.to_string()),
                ],
            });
            Ok(())
        } else {
            Err(lowering_error_at(
                expr.span.clone(),
                format!(
                    "Condition must be a comparison expression (e.g., 'x == 1'), an autovar command call, a variable, or a flag, found {:?}.",
                    expr.node
                ),
            ))
        }
    }

    /// Emits the autovar call in `expr` and returns its result variable.
    ///
    /// Returns `None` for other expressions, or an error if lowering fails.
    fn lower_operand_if_call(&mut self, expr: &Expression) -> ParseResult<Option<i32>> {
        if let Some((function, args, result_var)) = autovar_call_parts(expr, self.db, |variable| {
            self.resolve_arg_to_int(variable).ok()
        }) {
            self.lower_autovar_call(function, args, result_var, &expr.span)?;
            Ok(Some(result_var))
        } else {
            Ok(None)
        }
    }

    fn analyze_operand_after_call(
        &self,
        expr: &Expression,
        call_result: Option<i32>,
    ) -> ParseResult<(OperandType, i32)> {
        if let Some(var_result) = call_result {
            Ok((OperandType::Variable, var_result))
        } else {
            self.analyze_operand(expr)
        }
    }

    /// Emits `function` with `args` and `result_var` as its result destination.
    ///
    /// Prepares the result argument, then uses normal command lowering.
    /// Appends instructions and uses `source_span` to locate errors.
    /// Returns an error if lowering fails.
    fn lower_autovar_call(
        &mut self,
        function: &Expression,
        args: &[Expression],
        result_var: i32,
        source_span: &std::ops::Range<usize>,
    ) -> ParseResult<()> {
        let ExpressionKind::Identifier(name) = &function.node else {
            return Err(lowering_error_at(
                function.span.clone(),
                "Autovar call must use a command name".to_string(),
            ));
        };

        let cmd = self.db.get_command(name)?;

        let autovar_index = autovar_param_index(cmd);

        let mut final_args: Vec<Expression> = args.to_vec();

        if let Some(idx) = autovar_index {
            while final_args.len() < idx {
                let param = &cmd.params[final_args.len()];
                if let Some(default_str) = &param.default {
                    let substituted =
                        Self::substitute_default_params(default_str, &cmd.params, &final_args)?;
                    let lexer = Lexer::new(&substituted);
                    let mut parser = Parser::new(lexer);
                    let expr = parser.parse_expression(crate::compiler::ast::Precedence::Lowest)?;
                    final_args.push(expr);
                } else {
                    return Err(lowering_error(format!(
                        "Command '{}' missing required argument '{}' at position {}",
                        name,
                        param.name,
                        final_args.len()
                    )));
                }
            }

            final_args.push(Expression {
                node: ExpressionKind::Number(result_var),
                span: 0..0,
            });
        }

        // Result-variable collision checks cover direct arguments, not nested calls.
        if !cmd.is_macro()
            && let Some(arg) = final_args
                .iter()
                .find(|arg| self.command_call_parts(arg).is_some())
        {
            return Err(lowering_error_at(
                arg.span.clone(),
                "Nested command calls in autovar inputs are not supported".to_string(),
            ));
        }

        self.lower_command(name, &final_args, 0, source_span)
    }

    /// Resolve args, routing string literals into the correct text archive for the command.
    ///
    /// Two sources of archive override are tried in order:
    /// 1. The shared menu texts, for all texts of an entry (e.g. `AddMenuEntryImm`) unless
    ///    its menu uses the script's own texts.
    /// 2. For `text_slot` params, a sibling `text_archive` param in the same call (e.g. `MessageFromBank 1, "..."` writes
    ///    to archive 1 — the value of the first argument).
    fn resolve_args_for_command(
        &self,
        command: &str,
        params: &[crate::database::ParamDef],
        args: &[Expression],
    ) -> ParseResult<Vec<Arg>> {
        let menu_archive = if self.menu_uses_script_texts {
            None
        } else {
            self.msg_archive_for_command(command)
        };

        // Dynamic override: read the value of the `text_archive` param when present.
        let dynamic_archive: Option<u16> = if menu_archive.is_none() {
            params
                .iter()
                .position(|p| p.name == "text_archive")
                .and_then(|idx| args.get(idx))
                .and_then(|arg| self.resolve_arg_to_int(arg).ok())
                .and_then(|val| u16::try_from(val).ok())
        } else {
            None
        };

        args.iter()
            .enumerate()
            .map(|(i, arg)| {
                let override_for_arg = menu_archive.or_else(|| {
                    dynamic_archive.filter(|_| params.get(i).is_some_and(|p| p.name == "text_slot"))
                });
                self.resolve_arg_with_archive(
                    arg,
                    override_for_arg,
                    i == 0 && self.db.is_global_script_call(command),
                )
            })
            .collect()
    }

    /// Return the shared menu text archive ID if `command` adds a menu entry, or `None`.
    fn msg_archive_for_command(&self, command: &str) -> Option<u16> {
        uxie::Workspace::menu_entry_id(
            command,
            self.db.game_family().unwrap_or(uxie::GameFamily::Platinum),
        )
    }

    /// Resolve an expression where cross-file script references are not valid.
    fn resolve_arg(&self, expr: &Expression) -> ParseResult<Arg> {
        self.resolve_arg_with_archive(expr, None, false)
    }

    /// Resolves `expr` to a command argument or returns an error.
    ///
    /// `archive_override` selects the text archive for strings.
    /// `allow_global_script_ref` permits cross-file script references.
    /// String literals can be added to the project's text archive.
    #[allow(clippy::too_many_lines)]
    fn resolve_arg_with_archive(
        &self,
        expr: &Expression,
        archive_override: Option<u16>,
        allow_global_script_ref: bool,
    ) -> ParseResult<Arg> {
        match &expr.node {
            ExpressionKind::Identifier(name) => {
                if let Some(&val) = self.active_aliases.get(name) {
                    return Ok(Arg::Value(val));
                }

                match self.global_symbols.resolve(name) {
                    Some(SymbolType::Variable(id) | SymbolType::Constant(id)) => {
                        return Ok(Arg::Value(*id));
                    }
                    Some(SymbolType::Function | SymbolType::Label | SymbolType::Action) => {
                        return Ok(Arg::Pointer(name.clone()));
                    }
                    None => {}
                }
                if self
                    .inline_actions
                    .iter()
                    .any(|action| action.name == *name)
                {
                    return Ok(Arg::Pointer(name.clone()));
                }

                if let Some(db) = self.constants
                    && let Some(val) = db.get(name)
                {
                    return Ok(Arg::Value(val));
                }

                if let Some(cond) = ComparisonOperator::parse(name) {
                    return Ok(Arg::Value(cond as i32));
                }

                Err(lowering_error_at(
                    expr.span.clone(),
                    format!(
                        "Symbol '{}' could not be resolved (analysis should have caught this)",
                        name
                    ),
                ))
            }
            ExpressionKind::Number(val) => Ok(Arg::Value(*val)),
            ExpressionKind::Label(name) => Ok(Arg::Pointer(name.clone())),
            ExpressionKind::ModuleRef { module, label } => {
                if !allow_global_script_ref {
                    return Err(lowering_error_at(
                        expr.span.clone(),
                        "cross-file script references are only valid as the first argument to a global script call",
                    ));
                }
                let resolved = self
                    .project
                    .as_ref()
                    .ok_or_else(|| {
                        lowering_error_at(
                            expr.span.clone(),
                            "cross-file script references require a loaded project",
                        )
                    })?
                    .resolve_global_script_ref(module, label)
                    .map_err(|message| lowering_error_at(expr.span.clone(), message))?;
                self.global_script_dependencies
                    .borrow_mut()
                    .insert(resolved.path, xxh3_64(resolved.source.as_bytes()));
                Ok(Arg::Value(i32::from(resolved.script_id)))
            }
            ExpressionKind::String(segs) => {
                let flat = segs
                    .iter()
                    .map(|(s, _)| s.as_str())
                    .collect::<Vec<_>>()
                    .join(" ");
                let workspace = self
                    .project
                    .as_ref()
                    .and_then(|project| project.workspace())
                    .ok_or_else(|| {
                        lowering_error_at(
                            expr.span.clone(),
                            "string literals require a loaded project workspace",
                        )
                    })?;
                let archive_id =
                    if let Some(id) = archive_override {
                        id
                    } else {
                        workspace
                        .text_archive_for_script_file(&self.script_name)
                        .ok_or_else(|| {
                            lowering_error_at(expr.span.clone(), format!(
                                "cannot resolve text archive for '{}': string literals require \
                                     a project workspace with script-to-archive mapping",
                                self.script_name
                            ))
                        })?
                    };
                let index = workspace
                    .find_or_add_message(archive_id, &flat)
                    .map_err(|e| {
                        lowering_error_at(
                            expr.span.clone(),
                            format!("failed to write message to archive {archive_id}: {e}"),
                        )
                    })?;
                Ok(Arg::Value(i32::from(index)))
            }
            ExpressionKind::Infix {
                left,
                operator,
                right,
            } => {
                let left_val = self.resolve_arg(left)?.value("left arithmetic operand")?;
                let right_val = self.resolve_arg(right)?.value("right arithmetic operand")?;
                let result = match operator {
                    TokenType::Plus => left_val + right_val,
                    TokenType::Minus => left_val - right_val,
                    TokenType::Mul => left_val * right_val,
                    _ => {
                        return Err(lowering_error_at(
                            expr.span.clone(),
                            format!(
                                "Unsupported operator '{:?}' in compile-time arithmetic (only +, -, * are supported)",
                                operator
                            ),
                        ));
                    }
                };
                Ok(Arg::Value(result))
            }
            ExpressionKind::Prefix { operator, id } => {
                let val = self.resolve_arg(id)?.value("prefix operand")?;
                let result = match operator {
                    TokenType::Minus => -val,
                    _ => {
                        return Err(lowering_error_at(
                            expr.span.clone(),
                            format!(
                                "Unsupported prefix operator '{:?}' (only unary minus is supported)",
                                operator
                            ),
                        ));
                    }
                };
                Ok(Arg::Value(result))
            }
            ExpressionKind::Call {
                function,
                args,
                destination: None,
            } if matches!(&function.node, ExpressionKind::Identifier(n) if n == "format")
                && args.len() == 1
                && matches!(&args[0].node, ExpressionKind::String(_)) =>
            {
                let ExpressionKind::String(segs) = &args[0].node else {
                    return Err(lowering_error_at(
                        expr.span.clone(),
                        "format() requires a string literal argument",
                    ));
                };
                let text = format_string_segments(segs);
                let wrapped = uxie::format_message(&text).map_err(|e| {
                    lowering_error_at(expr.span.clone(), format!("failed to format message: {e}"))
                })?;
                let workspace = self
                    .project
                    .as_ref()
                    .and_then(|project| project.workspace())
                    .ok_or_else(|| {
                        lowering_error_at(
                            expr.span.clone(),
                            "format() requires a loaded project workspace",
                        )
                    })?;
                let archive_id = if let Some(id) = archive_override {
                    id
                } else {
                    workspace
                        .text_archive_for_script_file(&self.script_name)
                        .ok_or_else(|| {
                            lowering_error_at(
                                expr.span.clone(),
                                format!(
                                    "cannot resolve text archive for '{}': format() requires \
                                     a project workspace with script-to-archive mapping",
                                    self.script_name
                                ),
                            )
                        })?
                };
                let index = workspace
                    .find_or_add_message(archive_id, &wrapped)
                    .map_err(|e| {
                        lowering_error_at(
                            expr.span.clone(),
                            format!("failed to write message to archive {archive_id}: {e}"),
                        )
                    })?;
                Ok(Arg::Value(i32::from(index)))
            }
            ExpressionKind::Call { function, .. } => {
                if self.command_call_parts(expr).is_some() {
                    let ExpressionKind::Identifier(name) = &function.node else {
                        return Err(lowering_error_at(
                            expr.span.clone(),
                            "command call expression must use an identifier name",
                        ));
                    };
                    return Err(lowering_error_at(
                        expr.span.clone(),
                        format!("Command '{}' cannot be used as a plain value here", name),
                    ));
                }

                let expr_text = expr
                    .to_constant_eval_source()
                    .map_err(|message| lowering_error_at(expr.span.clone(), message))?;
                if let Some(constants) = self.constants
                    && let Some(value) = constants.evaluate_expression(&expr_text)
                {
                    return Ok(Arg::Value(value));
                }

                Err(lowering_error_at(
                    expr.span.clone(),
                    format!("Could not resolve '{}' as a constant expression", expr_text),
                ))
            }
            ExpressionKind::InlineAction { .. } => Err(lowering_error_at(
                expr.span.clone(),
                "Inline action was not extracted before argument resolution",
            )),
            ExpressionKind::Error => Err(lowering_error_at(
                expr.span.clone(),
                "Invalid expression in argument resolution".to_string(),
            )),
        }
    }

    /// Resolve a bare flag constant in a condition to its flag ID.
    ///
    /// Returns `None` unless `expr` is a flag (by uxie's constant family).
    fn flag_id_of(&self, expr: &Expression) -> Option<i32> {
        let ExpressionKind::Identifier(name) = &expr.node else {
            return None;
        };
        if self.active_aliases.contains_key(name) {
            return None;
        }
        if let Some(kind) = self.global_symbols.resolve(name)
            && !matches!(kind, SymbolType::Constant(_))
        {
            return None;
        }
        let db = self.constants?;
        let is_flag =
            uxie::ConstantFamily::from_symbol_name(name) == Some(uxie::ConstantFamily::Flag);
        if is_flag { db.get(name) } else { None }
    }

    fn analyze_operand(&self, expr: &Expression) -> ParseResult<(OperandType, i32)> {
        let arg = self.resolve_arg(expr)?;
        match arg {
            Arg::Value(v) => {
                if v >= 0x4000 {
                    Ok((OperandType::Variable, v))
                } else {
                    Ok((OperandType::Value, v))
                }
            }
            Arg::Pointer(name) => Err(lowering_error_at(
                expr.span.clone(),
                format!("Cannot use pointer '{}' in condition expression", name),
            )),
        }
    }

    fn swap_operator(token: &TokenType) -> TokenType {
        match token {
            TokenType::GreaterThan => TokenType::LesserThan,
            TokenType::LesserThan => TokenType::GreaterThan,
            TokenType::GreaterEqual => TokenType::LesserEqual,
            TokenType::LesserEqual => TokenType::GreaterEqual,
            _ => token.clone(),
        }
    }

    fn get_condition(token: &TokenType, swapped: bool) -> ComparisonOperator {
        use ComparisonOperator::{Different, Equal, Greater, GreaterEqual, Less, LessEqual};

        let effective_op = if swapped {
            Self::swap_operator(token)
        } else {
            token.clone()
        };

        match effective_op {
            TokenType::NotEqual => Different,
            TokenType::GreaterThan => Greater,
            TokenType::LesserThan => Less,
            TokenType::GreaterEqual => GreaterEqual,
            TokenType::LesserEqual => LessEqual,
            _ => Equal,
        }
    }

    fn get_inverted_condition(token: &TokenType, swapped: bool) -> ComparisonOperator {
        use ComparisonOperator::{Different, Equal, Greater, GreaterEqual, Less, LessEqual};

        let effective_op = if swapped {
            Self::swap_operator(token)
        } else {
            token.clone()
        };

        match effective_op {
            TokenType::NotEqual => Equal,
            TokenType::GreaterThan => LessEqual,
            TokenType::LesserThan => GreaterEqual,
            TokenType::GreaterEqual => Less,
            TokenType::LesserEqual => Greater,
            _ => Different,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler::analysis::Analyzer;
    use crate::compiler::ast::{Expression, ExpressionKind};
    use crate::compiler::lexer::Lexer;
    use crate::compiler::parser::Parser;
    use crate::database::{CommandType, ConstantDb, DatabaseMeta, DatabaseV2, ParamType, Variant};
    use crate::project::config::{
        DatabaseConfig, PathsConfig, ProjectMetadata, ProjectTypeConfig, RotomConfig,
        WorkspaceConfig,
    };
    use std::collections::HashMap;
    use std::sync::Arc;

    fn create_test_db() -> &'static DatabaseV2 {
        DatabaseV2::test_platinum()
    }

    fn project_for_workspace(workspace: Arc<uxie::Workspace>) -> Arc<ProjectContext> {
        let database_path = match workspace.family {
            uxie::GameFamily::HGSS => DatabaseV2::test_hgss_path(),
            uxie::GameFamily::DP | uxie::GameFamily::Platinum => DatabaseV2::test_platinum_path(),
        };
        let config = RotomConfig {
            format_version: 1,
            project: ProjectMetadata {
                name: "test".to_string(),
            },
            workspace: WorkspaceConfig {
                project_type: ProjectTypeConfig::Dspre,
                game_family: Some(workspace.family),
            },
            paths: PathsConfig {
                database_dir: ".rotom/command_database".to_string(),
                status_dir: ".rotom/status".to_string(),
                source_roots: Vec::new(),
                binary_roots: Vec::new(),
            },
            database: Some(DatabaseConfig {
                default_file: database_path.display().to_string(),
            }),
        };
        Arc::new(ProjectContext::from_parts(
            workspace.project_path.clone(),
            config,
            Arc::new(DatabaseV2::load(database_path).expect("failed to load test database")),
            ConstantDb::new(),
            Some(workspace),
        ))
    }

    fn create_view_rankings_shape_db() -> DatabaseV2 {
        let mut commands = HashMap::new();
        commands.insert(
            "ViewRankings".to_string(),
            Command {
                cmd_type: CommandType::ScriptCmd,
                id: Some(378),
                legacy_name: None,
                description: None,
                params: vec![
                    ParamDef {
                        name: "packed_page".to_string(),
                        param_type: ParamType::U16,
                        const_value: None,
                        default: None,
                        optional: false,
                    },
                    ParamDef {
                        name: "record".to_string(),
                        param_type: ParamType::Var,
                        const_value: None,
                        default: None,
                        optional: false,
                    },
                ],
                variants: Some(vec![Variant {
                    params: vec![
                        ParamDef {
                            name: "scope".to_string(),
                            param_type: ParamType::U16,
                            const_value: None,
                            default: None,
                            optional: false,
                        },
                        ParamDef {
                            name: "page".to_string(),
                            param_type: ParamType::U16,
                            const_value: None,
                            default: None,
                            optional: false,
                        },
                        ParamDef {
                            name: "record".to_string(),
                            param_type: ParamType::Var,
                            const_value: None,
                            default: None,
                            optional: false,
                        },
                    ],
                    desc: Some("decomp source form".to_string()),
                    condition: Some("3 args".to_string()),
                    expansion: None,
                    emit_args: Some(vec![
                        "$scope * 3 + $page".to_string(),
                        "$record".to_string(),
                    ]),
                }]),
                expansion: None,
            },
        );

        DatabaseV2 {
            meta: DatabaseMeta {
                version: "test".to_string(),
                generated_at: None,
                generated_from: None,
                decomp_repo: None,
                decomp_commit: None,
            },
            commands,
            sounds: HashMap::new(),
            overworld_directions: HashMap::new(),
            special_overworlds: HashMap::new(),
            id_index: std::sync::OnceLock::new(),
        }
    }

    fn parse_and_analyze(source: &str) -> (ScriptFile, SymbolTable) {
        let lexer = Lexer::new(source);
        let mut parser = Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let mut constants = ConstantDb::new();
        let db = create_test_db();
        constants.load_from_db(db);

        let mut analyzer = Analyzer::with_database(&constants, db);
        analyzer.analyze(&script_file).unwrap();

        (script_file, analyzer.symbols)
    }

    fn parse_and_analyze_with_db(source: &str, db: &DatabaseV2) -> (ScriptFile, SymbolTable) {
        let lexer = Lexer::new(source);
        let mut parser = Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let constants = ConstantDb::new();
        let mut analyzer = Analyzer::with_database(&constants, db);
        analyzer.analyze(&script_file).unwrap();

        (script_file, analyzer.symbols)
    }

    #[test]
    fn test_lower_simple_function() {
        let source = r"
script TestFunc #1:
    Message 1
    End
";
        let (script_file, symbols) = parse_and_analyze(source);
        let db = create_test_db();
        let mut lowerer = Lowerer::new(&symbols, db);

        let items = lowerer.lower_script_file(&script_file).unwrap();
        let functions: Vec<_> = items
            .iter()
            .filter(|i| matches!(i, TopLevelItem::Function(_)))
            .collect();

        assert_eq!(functions.len(), 1);
        match &functions[0] {
            TopLevelItem::Function(ir_func) => {
                assert_eq!(ir_func.name(), "TestFunc");
                assert_eq!(ir_func.headers.len(), 1);
                assert_eq!(ir_func.headers[0].id, Some(1));
                assert!(ir_func.is_public());
            }
            TopLevelItem::Action(_) => panic!("Expected script"),
        }
    }

    #[test]
    fn test_lower_simple_command() {
        let source = r"
script TestFunc #1:
    Message 42
    End
";
        let (script_file, symbols) = parse_and_analyze(source);
        let db = create_test_db();
        let mut lowerer = Lowerer::new(&symbols, db);

        let items = lowerer.lower_script_file(&script_file).unwrap();
        match &items[0] {
            TopLevelItem::Function(ir_func) => {
                assert_eq!(ir_func.instructions.len(), 2);
                match &ir_func.instructions[0] {
                    IrOpcode::Command { name, args } => {
                        assert_eq!(name, "Message");
                        assert_eq!(args.len(), 1);
                        assert_eq!(args[0].unwrap_value(), 42);
                    }
                    IrOpcode::Label(_) => panic!("Expected command"),
                }
            }
            TopLevelItem::Action(_) => panic!("Expected script"),
        }
    }

    #[test]
    fn test_lower_global_script_module_ref() {
        let source = "script Caller #1:\n    CallCommonScript CommonScripts::NewGame\n    End\n";
        let (script_file, symbols) = parse_and_analyze(source);
        let constants = ConstantDb::new();
        let temp = tempfile::tempdir().unwrap();
        let scripts_dir = temp.path().join("scripts");
        std::fs::create_dir(&scripts_dir).unwrap();
        std::fs::write(
            scripts_dir.join("0211.rotom"),
            "script NewGame #3:\n    End\n",
        )
        .unwrap();
        let mut workspace =
            uxie::Workspace::new(temp.path().to_path_buf(), uxie::game::Game::Platinum);
        workspace
            .scripts
            .load_dspre_script_dir(&scripts_dir)
            .unwrap();
        workspace.global_script_table = uxie::script_file::GlobalScriptTable::from_entries(vec![
            uxie::script_file::GlobalScriptEntry::new(2000, 211, 213, "Common Scripts"),
        ]);
        let workspace = Arc::new(workspace);
        let project = project_for_workspace(workspace);
        let mut lowerer = Lowerer::for_file(&symbols, &project, &constants, "0001".to_string());

        let items = lowerer.lower_script_file(&script_file).unwrap();

        assert_eq!(
            find_cmd(&items, "CallCommonScript").unwrap(),
            [Arg::Value(2002)]
        );
    }

    #[test]
    fn test_lower_command_variant_emit_args_rewrites_to_canonical_args() {
        let source = r"
script TestFunc #1:
    ViewRankings 1, 2, 0x800C
    End
";
        let db = create_view_rankings_shape_db();
        let (script_file, symbols) = parse_and_analyze_with_db(source, &db);
        let mut lowerer = Lowerer::new(&symbols, &db);

        let items = lowerer.lower_script_file(&script_file).unwrap();
        match &items[0] {
            TopLevelItem::Function(ir_func) => match &ir_func.instructions[0] {
                IrOpcode::Command { name, args } => {
                    assert_eq!(name, "ViewRankings");
                    assert_eq!(args.len(), 2);
                    assert_eq!(args[0].unwrap_value(), 5);
                    assert_eq!(args[1].unwrap_value(), 0x800C);
                }
                IrOpcode::Label(_) => panic!("Expected command"),
            },
            TopLevelItem::Action(_) => panic!("Expected script"),
        }
    }

    #[test]
    fn test_lower_command_variant_emit_args_preserves_canonical_shape() {
        let source = r"
script TestFunc #1:
    ViewRankings 5, 0x800C
    End
";
        let db = create_view_rankings_shape_db();
        let (script_file, symbols) = parse_and_analyze_with_db(source, &db);
        let mut lowerer = Lowerer::new(&symbols, &db);

        let items = lowerer.lower_script_file(&script_file).unwrap();
        match &items[0] {
            TopLevelItem::Function(ir_func) => match &ir_func.instructions[0] {
                IrOpcode::Command { name, args } => {
                    assert_eq!(name, "ViewRankings");
                    assert_eq!(args.len(), 2);
                    assert_eq!(args[0].unwrap_value(), 5);
                    assert_eq!(args[1].unwrap_value(), 0x800C);
                }
                IrOpcode::Label(_) => panic!("Expected command"),
            },
            TopLevelItem::Action(_) => panic!("Expected script"),
        }
    }

    #[test]
    fn test_lower_label() {
        // Idiomatic form: top-level label defined outside the script body.
        let source = r"
script TestFunc #1:
    Message 1
    Jump skip
    Message 2

skip:
    Message 3
    End
";
        let (script_file, symbols) = parse_and_analyze(source);
        let db = create_test_db();
        let mut lowerer = Lowerer::new(&symbols, db);

        let items = lowerer.lower_script_file(&script_file).unwrap();
        assert_eq!(
            items.len(),
            2,
            "expected TestFunc and skip as separate items"
        );
        match &items[0] {
            TopLevelItem::Function(ir_func) => {
                assert_eq!(
                    ir_func.instructions.len(),
                    3,
                    "TestFunc: Message 1, Jump, Message 2"
                );
            }
            TopLevelItem::Action(_) => panic!("Expected script"),
        }
        match &items[1] {
            TopLevelItem::Function(ir_func) => {
                assert_eq!(ir_func.instructions.len(), 2, "skip: Message 3, End");
            }
            TopLevelItem::Action(_) => panic!("Expected label function"),
        }
    }

    #[test]
    fn test_lower_dot_label_backward_compat() {
        // Dot-prefix notation is still accepted for backward compatibility.
        // .skip: terminates the script body just like a bare label would,
        // producing two separate top-level items with identical binary output.
        let source = r"
script TestFunc #1:
    Message 1
    Jump .skip
    Message 2
.skip:
    Message 3
    End
";
        let (script_file, symbols) = parse_and_analyze(source);
        let db = create_test_db();
        let mut lowerer = Lowerer::new(&symbols, db);

        let items = lowerer.lower_script_file(&script_file).unwrap();
        assert_eq!(
            items.len(),
            2,
            "expected TestFunc and .skip as separate items"
        );
        match &items[0] {
            TopLevelItem::Function(ir_func) => {
                assert_eq!(
                    ir_func.instructions.len(),
                    3,
                    "TestFunc: Message 1, Jump, Message 2"
                );
            }
            TopLevelItem::Action(_) => panic!("Expected script"),
        }
        match &items[1] {
            TopLevelItem::Function(ir_func) => {
                assert_eq!(ir_func.instructions.len(), 2, ".skip: Message 3, End");
            }
            TopLevelItem::Action(_) => panic!("Expected label function"),
        }
    }

    #[test]
    fn test_lower_action() {
        let source = r"
action TestAction:
    WalkNormalNorth 3
    EndMovement
";
        let (script_file, symbols) = parse_and_analyze(source);
        let db = create_test_db();
        let mut lowerer = Lowerer::new(&symbols, db);

        let items = lowerer.lower_script_file(&script_file).unwrap();
        let actions: Vec<_> = items
            .iter()
            .filter(|i| matches!(i, TopLevelItem::Action(_)))
            .collect();

        assert_eq!(actions.len(), 1);
        match &actions[0] {
            TopLevelItem::Action(ir_action) => {
                assert_eq!(ir_action.name, "TestAction");
                assert_eq!(ir_action.instructions.len(), 2);
            }
            TopLevelItem::Function(_) => panic!("Expected action"),
        }
    }

    #[test]
    fn test_lower_expression_number() {
        let source = "";
        let (_script_file, symbols) = parse_and_analyze(source);
        let db = create_test_db();
        let lowerer = Lowerer::new(&symbols, db);

        let expr = Expression {
            node: ExpressionKind::Number(42),
            span: 0..1,
        };
        let arg = lowerer.resolve_arg(&expr).unwrap();
        assert_eq!(arg.unwrap_value(), 42);
    }

    #[test]
    fn test_lower_expression_hex_number() {
        let source = "";
        let (_script_file, symbols) = parse_and_analyze(source);
        let db = create_test_db();
        let lowerer = Lowerer::new(&symbols, db);

        let expr = Expression {
            node: ExpressionKind::Number(0x42),
            span: 0..1,
        };
        let arg = lowerer.resolve_arg(&expr).unwrap();
        assert_eq!(arg.unwrap_value(), 0x42);
    }

    #[test]
    fn test_lower_if_statement() {
        let source = r"
script TestFunc #1:
    if 0x8000 == 1 then
        Message 1
    endif
    End
";
        let (script_file, symbols) = parse_and_analyze(source);
        let db = create_test_db();
        let mut lowerer = Lowerer::new(&symbols, db);

        let items = lowerer.lower_script_file(&script_file).unwrap();
        match &items[0] {
            TopLevelItem::Function(ir_func) => {
                assert!(ir_func.instructions.len() >= 4);

                let has_compare = ir_func.instructions.iter().any(|op| {
                    matches!(op, IrOpcode::Command { name, .. }
                        if name == "CompareVarValue" || name == "CompareVars")
                });
                let has_jump_if = ir_func
                    .instructions
                    .iter()
                    .any(|op| matches!(op, IrOpcode::Command { name, .. } if name == "JumpIf"));

                assert!(has_compare, "Should have CompareVarValue instruction");
                assert!(has_jump_if, "Should have JumpIf instruction");
            }
            TopLevelItem::Action(_) => panic!("Expected script"),
        }
    }

    #[test]
    fn test_lower_while_loop() {
        let source = r"
script TestFunc #1:
    while 0x8000 != 0 do
        SubVar 0x8000, 1
    endwhile
    End
";
        let (script_file, symbols) = parse_and_analyze(source);
        let db = create_test_db();
        let mut lowerer = Lowerer::new(&symbols, db);

        let items = lowerer.lower_script_file(&script_file).unwrap();
        match &items[0] {
            TopLevelItem::Function(ir_func) => {
                assert!(ir_func.instructions.len() >= 4);

                let has_compare = ir_func.instructions.iter().any(|op| {
                    matches!(op, IrOpcode::Command { name, .. }
                        if name == "CompareVarValue" || name == "CompareVars")
                });
                let has_jump_if = ir_func
                    .instructions
                    .iter()
                    .any(|op| matches!(op, IrOpcode::Command { name, .. } if name == "JumpIf"));

                assert!(has_compare, "Should have CompareVarValue instruction");
                assert!(has_jump_if, "Should have JumpIf instruction");
            }
            TopLevelItem::Action(_) => panic!("Expected script"),
        }
    }

    #[test]
    fn test_lower_if_else() {
        let source = r"
script TestFunc #1:
    if 0x8000 == 1 then
        Message 1
    else
        Message 2
    endif
    End
";
        let (script_file, symbols) = parse_and_analyze(source);
        let db = create_test_db();
        let mut lowerer = Lowerer::new(&symbols, db);

        let items = lowerer.lower_script_file(&script_file).unwrap();
        match &items[0] {
            TopLevelItem::Function(ir_func) => {
                assert!(
                    ir_func.instructions.len() >= 7,
                    "if/else should generate at least 7 instructions, got {}",
                    ir_func.instructions.len()
                );

                let label_count = ir_func
                    .instructions
                    .iter()
                    .filter(|op| matches!(op, IrOpcode::Label(_)))
                    .count();
                assert!(
                    label_count >= 2,
                    "if/else should generate at least 2 labels (else + end)"
                );

                let goto_count = ir_func
                    .instructions
                    .iter()
                    .filter(|op| matches!(op, IrOpcode::Command { name, .. } if name == "Jump"))
                    .count();
                assert!(
                    goto_count >= 1,
                    "if/else should have Jump to skip else block"
                );
            }
            TopLevelItem::Action(_) => panic!("Expected script"),
        }
    }

    #[test]
    fn test_lower_exact_logical_or_condition() {
        let source = r"
script TestFunc #1:
  GetPartyCount 0x800C
  if 0x800C == 0 || 0x800D == 0 then
      GoTo a
  else if 0x40F8 == 0 then
      GoTo b
  else
      GoTo a
  endif
  End

a:
  End

b:
  End
";
        let (script_file, symbols) = parse_and_analyze(source);
        let db = create_test_db();
        let mut lowerer = Lowerer::new(&symbols, db);

        let items = lowerer
            .lower_script_file(&script_file)
            .expect("the exact logical-or condition should lower successfully");
        let function = match &items[0] {
            TopLevelItem::Function(function) => function,
            TopLevelItem::Action(_) => panic!("expected a script function"),
        };
        let compare_count = function
            .instructions
            .iter()
            .filter(|op| matches!(op, IrOpcode::Command { name, .. } if name == "CompareVarValue"))
            .count();
        assert!(
            compare_count >= 3,
            "expected both OR operands to be compared"
        );
    }

    #[test]
    fn test_lower_logical_and_condition() {
        let source = r"
script TestFunc #1:
  GetPartyCount 0x800C
  if 0x800C == 0 && 0x800D == 0 then
      GoTo restInBed
  else
      GoTo HalloweenEventInit
  endif
  End

restInBed:
  End

HalloweenEventInit:
  End
";
        let (script_file, symbols) = parse_and_analyze(source);
        let db = create_test_db();
        let mut lowerer = Lowerer::new(&symbols, db);

        let items = lowerer
            .lower_script_file(&script_file)
            .expect("the logical-and condition should lower successfully");
        let function = match &items[0] {
            TopLevelItem::Function(function) => function,
            TopLevelItem::Action(_) => panic!("expected a script function"),
        };
        let jump_conditions: Vec<_> = function
            .instructions
            .iter()
            .filter_map(|op| match op {
                IrOpcode::Command { name, args } if name == "JumpIf" => {
                    Some(args[0].unwrap_value())
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            &jump_conditions[..2],
            &[
                ComparisonOperator::Different as i32,
                ComparisonOperator::Different as i32,
            ],
            "AND should branch on a false left operand before testing the right operand"
        );
    }

    #[test]
    fn test_lower_condition_operand_swap() {
        let source = r"
script TestFunc #1:
    if 5 == 0x8000 then
        Message 1
    endif
    End
";
        let (script_file, symbols) = parse_and_analyze(source);
        let db = create_test_db();
        let mut lowerer = Lowerer::new(&symbols, db);

        let items = lowerer.lower_script_file(&script_file).unwrap();
        match &items[0] {
            TopLevelItem::Function(ir_func) => {
                let compare = ir_func.instructions.iter().find(
                    |op| matches!(op, IrOpcode::Command { name, .. } if name == "CompareVarValue"),
                );

                assert!(compare.is_some(), "Should have CompareVarValue instruction");

                if let Some(IrOpcode::Command { args, .. }) = compare {
                    assert_eq!(
                        args[0].unwrap_value(),
                        0x8000,
                        "First arg should be the variable (swapped from RHS)"
                    );
                    assert_eq!(
                        args[1].unwrap_value(),
                        5,
                        "Second arg should be the value (swapped from LHS)"
                    );
                }
            }
            TopLevelItem::Action(_) => panic!("Expected script"),
        }
    }

    #[test]
    fn test_lower_arithmetic_expression() {
        let source = r"
script TestFunc #1:
    Message 1 + 2 * 3
    End
";
        let (script_file, symbols) = parse_and_analyze(source);
        let db = create_test_db();
        let mut lowerer = Lowerer::new(&symbols, db);

        let items = lowerer.lower_script_file(&script_file).unwrap();
        match &items[0] {
            TopLevelItem::Function(ir_func) => {
                let message = ir_func
                    .instructions
                    .iter()
                    .find(|op| matches!(op, IrOpcode::Command { name, .. } if name == "Message"));

                assert!(message.is_some(), "Should have Message instruction");

                if let Some(IrOpcode::Command { args, .. }) = message {
                    let value = args[0].unwrap_value();
                    assert!(
                        value == 7 || value == 9,
                        "Arithmetic should be evaluated at compile time, got {}",
                        value
                    );
                }
            }
            TopLevelItem::Action(_) => panic!("Expected script"),
        }
    }

    #[test]
    fn test_lowering_error_points_to_invalid_compile_time_expression() {
        let source = r"
script TestFunc #1:
    Message 1 == 2
    End
";
        let (script_file, symbols) = parse_and_analyze(source);
        let db = create_test_db();
        let mut lowerer = Lowerer::new(&symbols, db);

        let error = lowerer.lower_script_file(&script_file).unwrap_err();
        match error {
            crate::compiler::diagnostic::CompileError::Lowering {
                span: Some(span),
                message,
            } => {
                assert_eq!(&source[span], "1 == 2");
                assert!(message.contains("Unsupported operator 'Equal'"));
            }
            other => panic!("expected a spanned lowering error, got {other:?}"),
        }
    }

    #[test]
    fn test_macro_lowering_error_points_to_original_call() {
        let source = r"
script TestFunc #1:
    GoToIfEq 0x8000, 0 == 0, TestLabel
    End

TestLabel:
    End
";
        let (script_file, symbols) = parse_and_analyze(source);
        let db = create_test_db();
        let mut lowerer = Lowerer::new(&symbols, db);

        let error = lowerer.lower_script_file(&script_file).unwrap_err();
        match error {
            crate::compiler::diagnostic::CompileError::Lowering {
                span: Some(span),
                message,
            } => {
                assert_eq!(span.start, source.find("GoToIfEq").unwrap());
                assert!(source[span].contains("0 == 0"));
                assert!(message.contains("Unsupported operator 'Equal'"));
            }
            other => panic!("expected a spanned lowering error, got {other:?}"),
        }
    }

    #[test]
    fn test_lower_match_statement() {
        let source = r"
script TestFunc #1:
    match 0x8000 with
        case 0:
            Message 1
        case 1, 2:
            Message 2
        else:
            Message 3
    endmatch
    End
";
        let (script_file, symbols) = parse_and_analyze(source);
        let db = create_test_db();
        let mut lowerer = Lowerer::new(&symbols, db);

        let items = lowerer.lower_script_file(&script_file).unwrap();
        match &items[0] {
            TopLevelItem::Function(ir_func) => {
                let compare_count = ir_func
                    .instructions
                    .iter()
                    .filter(|op| {
                        matches!(op, IrOpcode::Command { name, .. } if name == "CompareVarValue")
                    })
                    .count();
                assert!(
                    compare_count >= 3,
                    "Should have at least 3 CompareVarValue for cases 0, 1, 2. Got {}",
                    compare_count
                );

                let goto_count = ir_func
                    .instructions
                    .iter()
                    .filter(|op| matches!(op, IrOpcode::Command { name, .. } if name == "Jump"))
                    .count();
                assert!(
                    goto_count >= 2,
                    "Should have Jump jumps to skip to end after each case. Got {}",
                    goto_count
                );

                let message_count = ir_func
                    .instructions
                    .iter()
                    .filter(|op| matches!(op, IrOpcode::Command { name, .. } if name == "Message"))
                    .count();
                assert_eq!(message_count, 3, "Should have 3 Message commands");
            }
            TopLevelItem::Action(_) => panic!("Expected script"),
        }
    }

    /// Extract the first function's instruction list from lowered items.
    fn ir_func(items: &[TopLevelItem]) -> &IrFunction {
        match &items[0] {
            TopLevelItem::Function(f) => f,
            TopLevelItem::Action(_) => panic!("Expected a function, got an action"),
        }
    }

    /// Return the names of every command opcode in emission order, skipping
    /// generated labels. Useful for asserting the overall command sequence
    /// emitted by a `Menu(...)` builder.
    fn cmd_names(items: &[TopLevelItem]) -> Vec<&str> {
        ir_func(items)
            .instructions
            .iter()
            .filter_map(|op| match op {
                IrOpcode::Command { name, .. } => Some(name.as_str()),
                IrOpcode::Label(_) => None,
            })
            .collect()
    }

    fn find_cmd<'a>(items: &'a [TopLevelItem], name: &str) -> Option<&'a [Arg]> {
        ir_func(items).instructions.iter().find_map(|op| match op {
            IrOpcode::Command { name: n, args } if n == name => Some(args.as_slice()),
            _ => None,
        })
    }

    /// All arg-lists for `name`, in emission order (use when a command repeats).
    fn find_cmds<'a>(items: &'a [TopLevelItem], name: &str) -> Vec<&'a [Arg]> {
        ir_func(items)
            .instructions
            .iter()
            .filter_map(|op| match op {
                IrOpcode::Command { name: n, args } if n == name => Some(args.as_slice()),
                _ => None,
            })
            .collect()
    }

    /// Build a test workspace with empty JSON text archives at the given IDs.
    fn workspace_with_archives(
        game: uxie::game::Game,
        archives: &[u16],
    ) -> (tempfile::TempDir, Arc<uxie::Workspace>) {
        let temp = tempfile::tempdir().expect("temp dir");
        let dir = temp.path().join("expanded/textArchives");
        std::fs::create_dir_all(&dir).expect("create archives dir");
        for &id in archives {
            std::fs::write(
                dir.join(format!("{id:04}.json")),
                r#"{"key":0,"messages":[]}"#,
            )
            .expect("write archive");
        }
        let mut ws = uxie::Workspace::new(temp.path().to_path_buf(), game);
        ws.global_script_table = uxie::script_file::GlobalScriptTable::from_entries(vec![
            uxie::script_file::GlobalScriptEntry::new(0, 1, 1, "test"),
        ]);
        (temp, Arc::new(ws))
    }

    #[test]
    fn test_lower_menu_builder_normal_local() {
        // Local normal menu: numeric msg IDs (no workspace/archive needed),
        // .cancel(Fallback) opts into B-exit. No prompt is emitted for normal
        // menus without .prompt.
        let source = r"
script Test #1:
    Menu(
        10 -> OptionA,
        11 -> OptionB,
    ).cancel(Fallback)
    End

OptionA:
    End
OptionB:
    End
Fallback:
    End
";
        let (script_file, symbols) = parse_and_analyze(source);
        let db = create_test_db();
        let mut lowerer = Lowerer::new(&symbols, db);
        let items = lowerer.lower_script_file(&script_file).unwrap();

        // Trailing "End" is the script's own terminator, not emitted by the builder.
        assert_eq!(
            cmd_names(&items),
            vec![
                "InitLocalTextMenu",
                "AddMenuEntryImm",
                "AddMenuEntryImm",
                "ShowMenu",
                "CompareVarValue",
                "JumpIf",
                "CompareVarValue",
                "JumpIf",
                "Jump",
                "End",
            ]
        );

        // Init: x=1, y=1, cursor=0, cancel=1 (B-exit enabled), selection=VAR_RESULT.
        let init = find_cmd(&items, "InitLocalTextMenu").unwrap();
        assert_eq!(
            init,
            [
                Arg::Value(1),
                Arg::Value(1),
                Arg::Value(0),
                Arg::Value(1),
                Arg::Value(VAR_RESULT),
            ]
        );

        // Entries: (msg 10, slot 0) and (msg 11, slot 1).
        assert_eq!(
            find_cmds(&items, "AddMenuEntryImm"),
            vec![
                &[Arg::Value(10), Arg::Value(0)][..],
                &[Arg::Value(11), Arg::Value(1)][..]
            ]
        );

        // Dispatch: JumpIf EQUAL to OptionA/OptionB, then Jump to Fallback (B-press).
        let jumps: Vec<String> = ir_func(&items)
            .instructions
            .iter()
            .filter_map(|op| match op {
                IrOpcode::Command { name, args } if name == "JumpIf" || name == "Jump" => {
                    args.iter().find_map(|a| match a {
                        Arg::Pointer(p) => Some(p.clone()),
                        Arg::Value(_) => None,
                    })
                }
                _ => None,
            })
            .collect();
        assert_eq!(jumps, vec!["OptionA", "OptionB", "Fallback"]);
    }

    #[test]
    fn test_lower_menu_builder_closes_prompt_before_dispatch() {
        let source = r"
script Test #1:
    Menu(
        10 -> OptionA,
    ).prompt(20)
    End

OptionA:
    End
";
        let (script_file, symbols) = parse_and_analyze(source);
        let db = create_test_db();
        let mut lowerer = Lowerer::new(&symbols, db);
        let items = lowerer.lower_script_file(&script_file).unwrap();

        assert_eq!(
            cmd_names(&items),
            vec![
                "Message",
                "InitLocalTextMenu",
                "AddMenuEntryImm",
                "ShowMenu",
                "CloseMessage",
                "CompareVarValue",
                "JumpIf",
                "End",
            ]
        );

        let mut emitter = crate::compiler::codegen::Emitter::new(db);
        emitter.emit_script_file(&items, 1).unwrap();
    }

    #[test]
    fn test_lower_menu_builder_list() {
        // Hover tuples + .width force list mode on Platinum. Hover text requires
        // an open message window, but does not require a synthetic local message.
        //
        // String-literal entries on a `MenuGlobal` route to the Platinum global
        // menu archive (361); the hover window is opened without using the
        // script's own archive (0001, from the source stem).
        let source = r#"
script Test #1:
    MenuGlobal(
        ("Yes", "yes-hover") -> A,
        "No"                  -> B,
    ).width(6)
    End

A:
    End
B:
    End
"#;
        let (script_file, symbols) = parse_and_analyze(source);
        let constants = ConstantDb::new();
        let (_temp, workspace) = workspace_with_archives(uxie::game::Game::Platinum, &[1, 361]);
        let project = project_for_workspace(workspace.clone());
        let mut lowerer = Lowerer::for_file(&symbols, &project, &constants, "0001".to_string());
        let items = lowerer.lower_script_file(&script_file).unwrap();

        // Open the hover window, then init/entries/show, close it, and dispatch.
        assert_eq!(
            cmd_names(&items),
            vec![
                "OpenMessage",
                "InitGlobalTextListMenu",
                "AddListMenuEntry",
                "AddListMenuEntry",
                "ShowListMenuSetWidth",
                "CloseMessage",
                "CompareVarValue",
                "JumpIf",
                "CompareVarValue",
                "JumpIf",
                "End",
            ]
        );

        // No .cancel → canExitWithB = FALSE.
        let init = find_cmd(&items, "InitGlobalTextListMenu").unwrap();
        assert_eq!(
            init[3],
            Arg::Value(0),
            "cancel must be FALSE without .cancel"
        );

        // Entries carry the resolved archive indices (label, hover, slot).
        assert_eq!(
            find_cmds(&items, "AddListMenuEntry"),
            vec![
                &[Arg::Value(0), Arg::Value(1), Arg::Value(0)][..],
                &[Arg::Value(2), Arg::Value(255), Arg::Value(1)][..],
            ]
        );

        // ShowListMenuSetWidth carries the width.
        assert_eq!(
            find_cmd(&items, "ShowListMenuSetWidth").unwrap(),
            [Arg::Value(6)]
        );

        // The string literals were written into the global menu archive (361),
        // in entry-resolution order: label, hover, label.
        assert_eq!(workspace.read_message(361, 0), Some("Yes".to_string()));
        assert_eq!(
            workspace.read_message(361, 1),
            Some("yes-hover".to_string())
        );
        assert_eq!(workspace.read_message(361, 2), Some("No".to_string()));
        assert!(find_cmd(&items, "Message").is_none());
        assert!(workspace.read_message(1, 0).is_none());
    }

    #[test]
    fn test_lower_menu_builder_list_without_text_does_not_require_archive() {
        let source = r"
script Test #1:
    Menu(
        10 -> A,
    ).scrollable()
    End

A:
    End
";
        let (script_file, symbols) = parse_and_analyze(source);
        let mut lowerer = Lowerer::new(&symbols, create_test_db());
        let items = lowerer.lower_script_file(&script_file).unwrap();

        assert_eq!(
            cmd_names(&items),
            vec![
                "InitLocalTextListMenu",
                "AddListMenuEntry",
                "ShowListMenu",
                "CompareVarValue",
                "JumpIf",
                "End",
            ]
        );
    }

    #[test]
    fn test_lower_menu_builder_rejects_invalid_hover_ids() {
        for (entry, expected) in [
            ("(300, 1)", "must fit in u8"),
            ("(1, 255)", "reserved message ID 255"),
        ] {
            let source =
                format!("script Test #1:\n    Menu({entry} -> A)\n    End\n\nA:\n    End\n");
            let (script_file, symbols) = parse_and_analyze(&source);
            let mut lowerer = Lowerer::new(&symbols, create_test_db());
            let error = lowerer.lower_script_file(&script_file).unwrap_err();

            assert!(error.to_string().contains(expected), "{error}");
        }
    }

    #[test]
    fn test_lower_menu_builder_anchor_emits_real_command() {
        let source = r"
script Test #1:
    Menu(
        10 -> A,
    ).anchor(right)
    End

A:
    End
";
        let (script_file, symbols) = parse_and_analyze(source);
        let db = create_test_db();
        let mut lowerer = Lowerer::new(&symbols, db);
        let items = lowerer.lower_script_file(&script_file).unwrap();

        assert_eq!(
            find_cmd(&items, "SetMenuXOriginSide").unwrap(),
            [Arg::Value(1)]
        );
        let mut emitter = crate::compiler::codegen::Emitter::new(db);
        emitter.emit_script_file(&items, 1).unwrap();
    }

    #[test]
    fn test_lower_menu_builder_local_strings_with_explicit_cancel_entry() {
        // A local `Menu` (not `MenuGlobal`) writes entry strings to the script's
        // own archive (0001 from the stem), NOT the global menu archive. Normal
        // menus also emit no `Message` without `.prompt`. The explicit cancel
        // form adds its text as a normal entry and uses its target for B-cancel.
        let source = r#"
script Test #1:
    Menu(
        "Yes" -> A,
    )
    .cancel("No" -> B)
    End

A:
    End
B:
    End
"#;
        let (script_file, symbols) = parse_and_analyze(source);
        let constants = ConstantDb::new();
        let (_temp, workspace) = workspace_with_archives(uxie::game::Game::Platinum, &[1]);
        let project = project_for_workspace(workspace.clone());
        let mut lowerer = Lowerer::for_file(&symbols, &project, &constants, "0001".to_string());
        let items = lowerer.lower_script_file(&script_file).unwrap();

        let names = cmd_names(&items);
        assert!(
            !names.contains(&"Message"),
            "normal menu must not emit a Message without .prompt"
        );

        // Entry strings resolved into the script's local archive (1), in order.
        assert_eq!(
            find_cmds(&items, "AddMenuEntryImm"),
            vec![
                &[Arg::Value(0), Arg::Value(0)][..],
                &[Arg::Value(1), Arg::Value(1)][..],
            ]
        );
        assert_eq!(workspace.read_message(1, 0), Some("Yes".to_string()));
        assert_eq!(workspace.read_message(1, 1), Some("No".to_string()));

        let init = find_cmd(&items, "InitLocalTextMenu").unwrap();
        assert_eq!(init[3], Arg::Value(1));
        let jumps: Vec<String> = ir_func(&items)
            .instructions
            .iter()
            .filter_map(|op| match op {
                IrOpcode::Command { name, args } if name == "JumpIf" || name == "Jump" => {
                    args.iter().find_map(|arg| match arg {
                        Arg::Pointer(target) => Some(target.clone()),
                        Arg::Value(_) => None,
                    })
                }
                _ => None,
            })
            .collect();
        assert_eq!(jumps, vec!["A", "B", "B"]);
    }

    #[test]
    fn test_lower_menu_builder_columns() {
        let source = r"
script Test #1:
    Menu(
        10 -> A,
        11 -> B,
        12 -> C,
        13 -> D,
    ).columns(2)
    End

A:
    End
B:
    End
C:
    End
D:
    End
";
        let (script_file, symbols) = parse_and_analyze(source);
        let db = create_test_db();
        let mut lowerer = Lowerer::new(&symbols, db);
        let items = lowerer.lower_script_file(&script_file).unwrap();

        assert!(cmd_names(&items).contains(&"ShowMenuMultiColumn"));
        assert_eq!(
            find_cmd(&items, "ShowMenuMultiColumn").unwrap(),
            [Arg::Value(2)]
        );
        assert!(!cmd_names(&items).contains(&"ShowMenu"));
    }

    #[test]
    fn test_lower_menu_builder_hgss() {
        let source = r#"
script Test #1:
    MenuGlobal(
        ("Label", "Hover") -> A,
    ).cancel("Cancel" -> B)
    End

A:
    End
B:
    End
"#;
        let db = DatabaseV2::test_hgss();
        let (script_file, symbols) = parse_and_analyze_with_db(source, db);
        let constants = ConstantDb::new();
        let (_temp, workspace) = workspace_with_archives(uxie::game::Game::HeartGold, &[191]);
        let project = project_for_workspace(workspace.clone());
        let mut lowerer = Lowerer::for_file(&symbols, &project, &constants, "0001".to_string());
        let items = lowerer.lower_script_file(&script_file).unwrap();

        assert_eq!(
            cmd_names(&items),
            vec![
                "OpenMessage",
                "MenuInitStdGmm",
                "MenuItemAdd",
                "MenuItemAdd",
                "MenuExec",
                "CloseMessage",
                "CompareVarValue",
                "JumpIf",
                "CompareVarValue",
                "JumpIf",
                "Jump",
                "End",
            ]
        );

        assert_eq!(
            find_cmds(&items, "MenuItemAdd"),
            vec![
                &[Arg::Value(0), Arg::Value(1), Arg::Value(0)][..],
                &[Arg::Value(2), Arg::Value(255), Arg::Value(1)][..],
            ]
        );
        assert_eq!(workspace.read_message(191, 0), Some("Label".to_string()));
        assert_eq!(workspace.read_message(191, 1), Some("Hover".to_string()));
        assert_eq!(workspace.read_message(191, 2), Some("Cancel".to_string()));

        // The cancel entry selects B, and pressing B uses the same target.
        let init = find_cmd(&items, "MenuInitStdGmm").unwrap();
        assert_eq!(init[3], Arg::Value(1));
        let jump = find_cmd(&items, "Jump").unwrap();
        assert_eq!(jump, [Arg::Pointer("B".to_string())]);
        let mut emitter = crate::compiler::codegen::Emitter::new(db);
        emitter.emit_script_file(&items, 1).unwrap();
    }

    #[test]
    fn test_lower_menu_builder_hgss_without_hover_does_not_open_message() {
        let source = r"
script Test #1:
    MenuGlobal(
        20 -> A,
    )
    End

A:
    End
";
        let (script_file, symbols) = parse_and_analyze_with_db(source, DatabaseV2::test_hgss());
        let constants = ConstantDb::new();
        let workspace = Arc::new(uxie::Workspace::new(
            std::path::PathBuf::new(),
            uxie::game::Game::HeartGold,
        ));
        let project = project_for_workspace(workspace);
        let mut lowerer = Lowerer::for_file(&symbols, &project, &constants, "t".to_string());
        let items = lowerer.lower_script_file(&script_file).unwrap();

        assert!(!cmd_names(&items).contains(&"OpenMessage"));
        assert_eq!(
            find_cmd(&items, "MenuItemAdd").unwrap(),
            &[Arg::Value(20), Arg::Value(255), Arg::Value(0)][..]
        );
    }

    #[test]
    fn test_lower_menu_builder_no_cancel_no_fallthrough_jump() {
        // Without .cancel, B-exit is disabled and no trailing Jump (else) is
        // emitted — the dispatch chain alone is emitted.
        let source = r"
script Test #1:
    Menu(
        10 -> A,
    )
    End

A:
    End
";
        let (script_file, symbols) = parse_and_analyze(source);
        let db = create_test_db();
        let mut lowerer = Lowerer::new(&symbols, db);
        let items = lowerer.lower_script_file(&script_file).unwrap();

        let names = cmd_names(&items);
        assert!(names.contains(&"ShowMenu"));
        assert!(
            !names.contains(&"Jump"),
            "no unconditional Jump without .cancel"
        );
        assert!(names.contains(&"JumpIf"));
        let init = find_cmd(&items, "InitLocalTextMenu").unwrap();
        assert_eq!(
            init[3],
            Arg::Value(0),
            "cancel must be FALSE without .cancel"
        );
    }

    #[test]
    fn test_lower_break_statement() {
        let source = r"
script TestFunc #1:
    while 0x8000 != 0 do
        if 0x8000 == 5 then
            break
        endif
        SubVar 0x8000, 1
    endwhile
    End
";
        let (script_file, symbols) = parse_and_analyze(source);
        let db = create_test_db();
        let mut lowerer = Lowerer::new(&symbols, db);

        let items = lowerer.lower_script_file(&script_file).unwrap();
        match &items[0] {
            TopLevelItem::Function(ir_func) => {
                let labels: Vec<_> = ir_func
                    .instructions
                    .iter()
                    .filter_map(|op| {
                        if let IrOpcode::Label(name) = op {
                            Some(name.clone())
                        } else {
                            None
                        }
                    })
                    .collect();

                let while_end_label = labels
                    .iter()
                    .find(|l| l.contains("while_end"))
                    .expect("Should have while_end label");

                let goto_to_while_end = ir_func.instructions.iter().any(|op| {
                    matches!(op, IrOpcode::Command { name, args }
                    if name == "Jump" && args.iter().any(|a| {
                        matches!(a, Arg::Pointer(p) if p == while_end_label)
                    }))
                });

                assert!(
                    goto_to_while_end,
                    "Break should generate Jump to while_end label"
                );
            }
            TopLevelItem::Action(_) => panic!("Expected script"),
        }
    }

    #[test]
    fn test_break_outside_loop_fails() {
        let source = r"
script TestFunc #1:
    break
    End
";
        let lexer = Lexer::new(source);
        let mut parser = Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let mut constants = ConstantDb::new();
        let db = create_test_db();
        constants.load_from_db(db);

        let mut analyzer = Analyzer::with_database(&constants, db);
        let result = analyzer.analyze(&script_file);

        assert!(
            result.is_err(),
            "Break outside loop should fail during analysis"
        );
        let err = result.unwrap_err();
        assert!(
            format!("{:?}", err).contains("break statement can only be used inside a while loop"),
            "Error should mention break outside loop"
        );
    }

    #[test]
    fn test_lower_autovar_uses_command_emit_args() {
        let mut db = DatabaseV2::load(DatabaseV2::test_platinum_path()).unwrap();
        let cmd = db.commands.get_mut("GetPlayerStarterSpecies").unwrap();
        let emit_args = vec![format!("${}", cmd.params[0].name)];
        let mut params = cmd.params.clone();
        // This test-only source default must not become an extra opcode argument.
        params.push(ParamDef {
            name: "unused".to_string(),
            param_type: ParamType::U16,
            const_value: None,
            default: Some("0".to_string()),
            optional: false,
        });
        cmd.variants = Some(vec![Variant {
            params,
            desc: None,
            condition: Some("1 arg".to_string()),
            expansion: None,
            emit_args: Some(emit_args),
        }]);
        let source =
            "script Test #1:\n    PlayCry GetPlayerStarterSpecies().into(0x8004)\n    End\n";
        let (file, symbols) = parse_and_analyze_with_db(source, &db);
        let mut lowerer = Lowerer::new(&symbols, &db);
        let items = lowerer.lower_script_file(&file).unwrap();
        let TopLevelItem::Function(function) = &items[0] else {
            panic!("Expected script");
        };
        assert!(matches!(
            &function.instructions[0],
            IrOpcode::Command { name, args }
                if name == "GetPlayerStarterSpecies" && args == &[Arg::Value(0x8004)]
        ));
        assert!(matches!(
            &function.instructions[1],
            IrOpcode::Command { name, args }
                if name == "PlayCry" && args == &[Arg::Value(0x8004), Arg::Value(0)]
        ));
    }

    #[test]
    fn test_lower_autovar_macro_uses_command_expansion() {
        for (call, variable) in [
            ("LoadNationalDexRating()", VAR_RESULT),
            ("LoadNationalDexRating().into(0x8004)", 0x8004),
        ] {
            let source = format!("script Test #1:\n    PlayCry {call}\n    End\n");
            let (file, symbols) = parse_and_analyze(&source);
            let db = create_test_db();
            let mut constants = ConstantDb::new();
            constants.load_from_db(db);
            let mut lowerer = Lowerer::with_constants(&symbols, db, &constants);
            let items = lowerer.lower_script_file(&file).unwrap();
            let TopLevelItem::Function(function) = &items[0] else {
                panic!("Expected script");
            };
            assert!(matches!(
                &function.instructions[0],
                IrOpcode::Command { name, args }
                    if name == "LoadPokedexRating" && args == &[Arg::Value(1), Arg::Value(variable)]
            ));
            assert!(matches!(
                &function.instructions[1],
                IrOpcode::Command { name, args }
                    if name == "PlayCry" && args == &[Arg::Value(variable), Arg::Value(0)]
            ));
        }
    }

    #[test]
    fn test_macro_input_collisions_are_checked_at_consumers() {
        for combined in [false, true] {
            let mut db = DatabaseV2::load(DatabaseV2::test_platinum_path()).unwrap();
            let cmd = db.commands.get_mut("LoadNationalDexRating").unwrap();
            let result = cmd.params[0].clone();
            let result_name = result.name.clone();
            // This test-only macro consumes its inputs either separately or together.
            cmd.params = ["first", "second"]
                .into_iter()
                .map(|name| ParamDef {
                    name: name.to_string(),
                    param_type: ParamType::Var,
                    const_value: None,
                    default: None,
                    optional: false,
                })
                .chain([result])
                .collect();
            let mut expansion = if combined {
                vec!["PlayCry $first, $second".to_string()]
            } else {
                vec!["PlayCry $first".to_string(), "PlayCry $second".to_string()]
            };
            expansion.push(format!("LoadPokedexRating TRUE, ${result_name}"));
            cmd.expansion = Some(expansion);
            for statement in [
                "LoadNationalDexRating GetPlayerStarterSpecies(), GetPlayerStarterSpecies(), 0x8004",
                "PlayCry LoadNationalDexRating(GetPlayerStarterSpecies(), GetPlayerStarterSpecies()).into(0x8004)",
            ] {
                let source = format!("script Test #1:\n    {statement}\n    End\n");
                let (file, symbols) = parse_and_analyze_with_db(&source, &db);
                let mut constants = ConstantDb::new();
                constants.load_from_db(&db);
                let mut lowerer = Lowerer::with_constants(&symbols, &db, &constants);
                let result = lowerer.lower_script_file(&file);
                if combined {
                    assert!(
                        result
                            .unwrap_err()
                            .to_string()
                            .contains("would overwrite result variable 0x800C"),
                        "{statement}"
                    );
                } else {
                    let items = result.unwrap();
                    let TopLevelItem::Function(function) = &items[0] else {
                        panic!("Expected script");
                    };
                    let names: Vec<_> = function
                        .instructions
                        .iter()
                        .filter_map(|op| match op {
                            IrOpcode::Command { name, .. } => Some(name.as_str()),
                            IrOpcode::Label(_) => None,
                        })
                        .collect();
                    assert_eq!(
                        &names[..5],
                        [
                            "GetPlayerStarterSpecies",
                            "PlayCry",
                            "GetPlayerStarterSpecies",
                            "PlayCry",
                            "LoadPokedexRating"
                        ],
                        "{statement}"
                    );
                }
            }
        }
    }

    #[test]
    fn test_lower_autovar_nested_inputs_remain_unsupported() {
        let source = "script Test #1:\n    if AddItem(GetPlayerStarterSpecies().into(0x8004), 1).into(0x8005) then\n    endif\n    End\n";
        let (file, symbols) = parse_and_analyze(source);
        let mut lowerer = Lowerer::new(&symbols, create_test_db());
        let error = lowerer.lower_script_file(&file).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Nested command calls in autovar inputs are not supported"),
            "{error}"
        );
    }

    #[test]
    fn test_lower_autovar_command_argument() {
        for (command, consumer, consumer_args) in [
            (
                "PlayCry GetPlayerStarterSpecies()",
                "PlayCry",
                vec![Arg::Value(VAR_RESULT), Arg::Value(0)],
            ),
            (
                "PlayCry(GetPlayerStarterSpecies())",
                "PlayCry",
                vec![Arg::Value(VAR_RESULT), Arg::Value(0)],
            ),
            (
                "PlayCry GetPlayerStarterSpecies(), 0",
                "PlayCry",
                vec![Arg::Value(VAR_RESULT), Arg::Value(0)],
            ),
            (
                "PlayCry 0, GetPlayerStarterSpecies()",
                "PlayCry",
                vec![Arg::Value(0), Arg::Value(VAR_RESULT)],
            ),
            (
                "SetVar 0x8000, GetPlayerStarterSpecies()",
                "SetVarFromVar",
                vec![Arg::Value(0x8000), Arg::Value(VAR_RESULT)],
            ),
        ] {
            // Range constants normally come from the project's decomp headers.
            let source = format!(
                "alias 0x4120 as VARS_END\n\
                 alias 0x8000 as SCRIPT_LOCAL_VARS_START\n\
                 alias 0x800D as SCRIPT_LOCAL_VARS_END\n\
                 script TestFunc #1:\n    {command}\n    End\n"
            );
            let (script_file, symbols) = parse_and_analyze(&source);
            let db = create_test_db();
            let mut constants = ConstantDb::new();
            constants.load_from_db(db);
            let mut lowerer = Lowerer::with_constants(&symbols, db, &constants);
            let items = lowerer.lower_script_file(&script_file).unwrap();
            let TopLevelItem::Function(function) = &items[0] else {
                panic!("Expected script");
            };
            let instructions: Vec<_> = function
                .instructions
                .iter()
                .map(|op| match op {
                    IrOpcode::Command { name, args } => (name.as_str(), args.clone()),
                    IrOpcode::Label(_) => panic!("Expected command"),
                })
                .collect();
            assert_eq!(
                instructions,
                vec![
                    ("GetPlayerStarterSpecies", vec![Arg::Value(VAR_RESULT)]),
                    (consumer, consumer_args),
                    ("End", vec![]),
                ],
                "{command}"
            );
        }
    }

    /// Checks that macros keep the call next to its consumer, including with `.into()`.
    #[test]
    fn test_lower_autovar_argument_after_macro_result_write() {
        let mut db = DatabaseV2::load(DatabaseV2::test_platinum_path()).unwrap();
        // A test-only macro that overwrites VAR_RESULT before consuming its argument.
        db.commands.insert(
            "TestCry".to_string(),
            Command {
                cmd_type: CommandType::Macro,
                id: None,
                legacy_name: None,
                description: None,
                params: vec![ParamDef {
                    name: "species".to_string(),
                    param_type: ParamType::Var,
                    const_value: None,
                    default: None,
                    optional: false,
                }],
                variants: None,
                expansion: Some(vec![
                    "SetVarFromValue 0x800C, 0".to_string(),
                    "PlayCry $species".to_string(),
                ]),
            },
        );
        for (call, variable) in [
            ("GetPlayerStarterSpecies()", VAR_RESULT),
            ("GetPlayerStarterSpecies().into(0x8004)", 0x8004),
            (
                "GetPlayerStarterSpecies().into((0x8004 - 0x4000) * 2)",
                0x8008,
            ),
        ] {
            let source = format!("script TestFunc #1:\n    TestCry {call}\n    End\n");
            let (script_file, symbols) = parse_and_analyze_with_db(&source, &db);
            let mut lowerer = Lowerer::new(&symbols, &db);
            let items = lowerer.lower_script_file(&script_file).unwrap();
            let TopLevelItem::Function(function) = &items[0] else {
                panic!("Expected script");
            };
            let instructions: Vec<_> = function
                .instructions
                .iter()
                .map(|op| match op {
                    IrOpcode::Command { name, args } => (name.as_str(), args.clone()),
                    IrOpcode::Label(_) => panic!("Expected command"),
                })
                .collect();
            assert_eq!(
                instructions,
                vec![
                    (
                        "SetVarFromValue",
                        vec![Arg::Value(VAR_RESULT), Arg::Value(0)]
                    ),
                    ("GetPlayerStarterSpecies", vec![Arg::Value(variable)]),
                    ("PlayCry", vec![Arg::Value(variable), Arg::Value(0)]),
                    ("End", vec![]),
                ],
            );
        }
    }

    #[test]
    fn test_lower_autovar_into_arguments_and_macro_variants() {
        for (command, consumer, consumer_args) in [
            (
                "PlayCry GetPlayerStarterSpecies().into(RESULT)",
                "PlayCry",
                vec![Arg::Value(0x8004), Arg::Value(0)],
            ),
            (
                "SetVar 0x8000, GetPlayerStarterSpecies().into(RESULT)",
                "SetVarFromVar",
                vec![Arg::Value(0x8000), Arg::Value(0x8004)],
            ),
        ] {
            let source = format!(
                "alias 0x4120 as VARS_END\n\
                 alias 0x8000 as SCRIPT_LOCAL_VARS_START\n\
                 alias 0x800D as SCRIPT_LOCAL_VARS_END\n\
                 alias 0x8004 as RESULT\n\
                 script Test #1:\n    {command}\n    End\n"
            );
            let (file, symbols) = parse_and_analyze(&source);
            let db = create_test_db();
            let mut constants = ConstantDb::new();
            constants.load_from_db(db);
            let mut lowerer = Lowerer::with_constants(&symbols, db, &constants);
            let items = lowerer.lower_script_file(&file).unwrap();
            let TopLevelItem::Function(function) = &items[0] else {
                panic!("Expected script");
            };
            let commands: Vec<_> = function
                .instructions
                .iter()
                .map(|op| match op {
                    IrOpcode::Command { name, args } => (name.as_str(), args.clone()),
                    IrOpcode::Label(_) => panic!("Expected command"),
                })
                .collect();
            assert_eq!(
                commands,
                vec![
                    ("GetPlayerStarterSpecies", vec![Arg::Value(0x8004)]),
                    (consumer, consumer_args),
                    ("End", vec![]),
                ],
                "{command}"
            );
        }
    }

    #[test]
    fn test_lower_autovar_into_allows_distinct_argument_destinations() {
        for (command, left_var, right_var) in [
            (
                "PlayCry GetPlayerStarterSpecies().into(0x8004), GetPlayerStarterSpecies().into(0x8005)",
                0x8004,
                0x8005,
            ),
            (
                "PlayCry GetPlayerStarterSpecies(), GetPlayerStarterSpecies().into(RESULT)",
                VAR_RESULT,
                0x8004,
            ),
            (
                "PlayCry GetPlayerStarterSpecies().into(RESULT), GetPlayerStarterSpecies().into(RESULT + 1)",
                0x8004,
                0x8005,
            ),
        ] {
            let source =
                format!("alias 0x8004 as RESULT\nscript Test #1:\n    {command}\n    End\n");
            let (file, symbols) = parse_and_analyze(&source);
            let mut lowerer = Lowerer::new(&symbols, create_test_db());
            let items = lowerer.lower_script_file(&file).unwrap();
            let TopLevelItem::Function(function) = &items[0] else {
                panic!("Expected script");
            };
            let commands: Vec<_> = function
                .instructions
                .iter()
                .map(|op| match op {
                    IrOpcode::Command { name, args } => (name.as_str(), args.clone()),
                    IrOpcode::Label(_) => panic!("Expected command"),
                })
                .collect();
            assert_eq!(
                commands,
                vec![
                    ("GetPlayerStarterSpecies", vec![Arg::Value(left_var)]),
                    ("GetPlayerStarterSpecies", vec![Arg::Value(right_var)]),
                    ("PlayCry", vec![Arg::Value(left_var), Arg::Value(right_var)]),
                    ("End", vec![]),
                ],
                "{command}"
            );
        }
    }

    /// Checks the result variables used by conditions, matches, and short-circuit expressions.
    #[test]
    fn test_lower_autovar_into_conditions_and_match() {
        for (statement, result_vars, comparison, comparison_args) in [
            (
                "if GetPlayerStarterSpecies().into(RESULT) then\n    endif",
                vec![0x8004],
                "CompareVarValue",
                [0x8004, 0],
            ),
            (
                "if not GetPlayerStarterSpecies().into(RESULT) then\n    endif",
                vec![0x8004],
                "CompareVarValue",
                [0x8004, 0],
            ),
            (
                "if GetPlayerStarterSpecies().into(RESULT) == 1 then\n    endif",
                vec![0x8004],
                "CompareVarValue",
                [0x8004, 1],
            ),
            (
                "if 1 == GetPlayerStarterSpecies().into(RESULT) then\n    endif",
                vec![0x8004],
                "CompareVarValue",
                [0x8004, 1],
            ),
            (
                "if GetPlayerStarterSpecies().into(RESULT) == GetPlayerStarterSpecies().into(0x8005) then\n    endif",
                vec![0x8004, 0x8005],
                "CompareVars",
                [0x8004, 0x8005],
            ),
            (
                "if GetPlayerStarterSpecies() == GetPlayerStarterSpecies().into(RESULT) then\n    endif",
                vec![VAR_RESULT, 0x8004],
                "CompareVars",
                [VAR_RESULT, 0x8004],
            ),
            (
                "if GetPlayerStarterSpecies().into(RESULT) == 1 and GetPlayerStarterSpecies().into(RESULT) == 2 then\n    endif",
                vec![0x8004, 0x8004],
                "CompareVarValue",
                [0x8004, 1],
            ),
            (
                "if GetPlayerStarterSpecies().into(RESULT) == 1 or GetPlayerStarterSpecies().into(RESULT) == 2 then\n    endif",
                vec![0x8004, 0x8004],
                "CompareVarValue",
                [0x8004, 1],
            ),
            (
                "match GetPlayerStarterSpecies().into(RESULT) with\n    case 1:\n        End\n    case 2:\n        End\n    endmatch",
                vec![0x8004],
                "CompareVarValue",
                [0x8004, 1],
            ),
            (
                "while GetPlayerStarterSpecies().into(RESULT) do\n    break\n    endwhile",
                vec![0x8004],
                "CompareVarValue",
                [0x8004, 0],
            ),
        ] {
            let source =
                format!("alias 0x8004 as RESULT\nscript Test #1:\n    {statement}\n    End\n");
            let (file, symbols) = parse_and_analyze(&source);
            let mut lowerer = Lowerer::new(&symbols, create_test_db());
            let items = lowerer.lower_script_file(&file).unwrap();
            let TopLevelItem::Function(function) = &items[0] else {
                panic!("Expected script");
            };
            let actual_vars: Vec<_> = function
                .instructions
                .iter()
                .filter_map(|op| match op {
                    IrOpcode::Command { name, args } if name == "GetPlayerStarterSpecies" => {
                        Some(args[0].clone())
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(
                actual_vars,
                result_vars.into_iter().map(Arg::Value).collect::<Vec<_>>(),
                "{statement}"
            );
            assert!(
                function.instructions.iter().any(|op| matches!(
                    op, IrOpcode::Command { name, args }
                        if name == comparison && args == &comparison_args.map(Arg::Value)
                )),
                "{statement}"
            );
        }
    }

    /// Checks that calls sharing a destination are rejected, including aliases and the default.
    #[test]
    fn test_lower_multiple_autovar_calls_rejected() {
        for (statement, variable) in [
            (
                "PlayCry GetPlayerStarterSpecies(), GetPlayerStarterSpecies()",
                VAR_RESULT,
            ),
            (
                "if GetPlayerStarterSpecies() == GetPlayerStarterSpecies() then\n    endif",
                VAR_RESULT,
            ),
            (
                "PlayCry GetPlayerStarterSpecies().into(0x8004), GetPlayerStarterSpecies().into(0x8004)",
                0x8004,
            ),
            (
                "if GetPlayerStarterSpecies().into(RESULT) == GetPlayerStarterSpecies().into(0x8004) then\n    endif",
                0x8004,
            ),
            (
                "PlayCry GetPlayerStarterSpecies(), GetPlayerStarterSpecies().into(0x800C)",
                VAR_RESULT,
            ),
            (
                "if GetPlayerStarterSpecies() == GetPlayerStarterSpecies().into(0x800C) then\n    endif",
                VAR_RESULT,
            ),
        ] {
            let source =
                format!("alias 0x8004 as RESULT\nscript TestFunc #1:\n    {statement}\n    End\n");
            let (script_file, symbols) = parse_and_analyze(&source);
            let db = create_test_db();
            let mut lowerer = Lowerer::new(&symbols, db);
            let error = lowerer.lower_script_file(&script_file).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains(&format!("would overwrite result variable {variable:#06X}")),
                "{error}"
            );
        }
    }

    #[test]
    fn test_lower_autovar_call_bare_condition() {
        let source = r"
script TestFunc #1:
    if CheckPlayerOnBike() then
        Message 1
    endif
    End
";
        let (script_file, symbols) = parse_and_analyze(source);
        let db = create_test_db();
        let mut lowerer = Lowerer::new(&symbols, db);

        let items = lowerer.lower_script_file(&script_file).unwrap();
        match &items[0] {
            TopLevelItem::Function(ir_func) => {
                let has_check_bike = ir_func.instructions.iter().any(|op| {
                    matches!(op, IrOpcode::Command { name, .. } if name == "CheckPlayerOnBike")
                });
                assert!(has_check_bike, "Should emit CheckPlayerOnBike command");

                let has_compare = ir_func.instructions.iter().any(|op| {
                    matches!(op, IrOpcode::Command { name, args }
                        if name == "CompareVarValue"
                        && args.len() == 2
                        && matches!(&args[0], Arg::Value(0x800C))
                        && matches!(&args[1], Arg::Value(0)))
                });
                assert!(
                    has_compare,
                    "Should emit CompareVarValue with VAR_RESULT and 0"
                );
            }
            TopLevelItem::Action(_) => panic!("Expected script"),
        }
    }

    #[test]
    fn test_lower_negated_autovar_truthiness() {
        let source = r"
script TestFunc #1:
    if !CheckBattleIsLost() then
        Message 1
    endif
    End
";
        let (script_file, symbols) = parse_and_analyze(source);
        let db = create_test_db();
        let mut lowerer = Lowerer::new(&symbols, db);

        let items = lowerer.lower_script_file(&script_file).unwrap();

        assert_eq!(
            find_cmd(&items, "CompareVarValue").unwrap(),
            [Arg::Value(VAR_RESULT), Arg::Value(0)]
        );
        assert_eq!(
            find_cmd(&items, "JumpIf").unwrap()[0],
            Arg::Value(ComparisonOperator::Different as i32)
        );
    }

    #[test]
    fn test_lower_negated_variable_truthiness_after_explicit_command() {
        let source = r"
script TestFunc #1:
    CheckBattleIsLost 0x800C
    if !0x800C then
        Message 1
    endif
    End
";
        let (script_file, symbols) = parse_and_analyze(source);
        let db = create_test_db();
        let mut lowerer = Lowerer::new(&symbols, db);

        let items = lowerer.lower_script_file(&script_file).unwrap();

        assert_eq!(
            find_cmd(&items, "CompareVarValue").unwrap(),
            [Arg::Value(VAR_RESULT), Arg::Value(0)]
        );
        assert_eq!(
            find_cmd(&items, "JumpIf").unwrap()[0],
            Arg::Value(ComparisonOperator::Different as i32)
        );
    }

    #[test]
    fn test_lower_negated_comparison() {
        let source = r"
script TestFunc #1:
    if !(0x800C == 0) then
        Message 1
    endif
    End
";
        let (script_file, symbols) = parse_and_analyze(source);
        let db = create_test_db();
        let mut lowerer = Lowerer::new(&symbols, db);

        let items = lowerer.lower_script_file(&script_file).unwrap();

        assert_eq!(
            find_cmd(&items, "CompareVarValue").unwrap(),
            [Arg::Value(VAR_RESULT), Arg::Value(0)]
        );
        assert_eq!(
            find_cmd(&items, "JumpIf").unwrap()[0],
            Arg::Value(ComparisonOperator::Equal as i32)
        );
    }

    #[test]
    fn test_lower_flag_truthiness() {
        let source = r"
script TestFunc #1:
    if FLAG_EXAMPLE then
        Message 1
    endif
    End
";

        let db = create_test_db();
        let mut symbols = uxie::SymbolTable::new();
        symbols.load_header_str("#define FLAG_EXAMPLE 123").unwrap();
        let mut constants = ConstantDb::new();
        constants.load_from_db(db);
        constants.load_decomp_symbols(std::path::Path::new(""), symbols);

        let lexer = Lexer::new(source);
        let mut parser = Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let mut analyzer = Analyzer::with_database(&constants, db);
        analyzer.analyze(&script_file).unwrap();

        let mut lowerer = Lowerer::with_constants(&analyzer.symbols, db, &constants);
        let items = lowerer.lower_script_file(&script_file).unwrap();

        match &items[0] {
            TopLevelItem::Function(ir_func) => {
                let check = ir_func.instructions.iter().any(|op| {
                    matches!(op, IrOpcode::Command { name, args }
                        if name == "CheckFlag"
                        && args.len() == 1
                        && matches!(&args[0], Arg::Value(123)))
                });
                assert!(
                    check,
                    "Should emit CheckFlag 123, got: {:?}",
                    ir_func.instructions
                );

                let jump = ir_func.instructions.iter().any(|op| {
                    matches!(op, IrOpcode::Command { name, args, .. }
                        if name == "JumpIf"
                        && !args.is_empty()
                        && matches!(&args[0], Arg::Value(0)))
                });
                assert!(
                    jump,
                    "Should emit JumpIf 0 (unset) to skip body when flag is clear, got: {:?}",
                    ir_func.instructions
                );
            }
            TopLevelItem::Action(_) => panic!("Expected script"),
        }
    }

    #[test]
    fn test_lower_negated_flag_truthiness() {
        let source = r"
script TestFunc #1:
    if !FLAG_EXAMPLE then
        Message 1
    endif
    End
";

        let db = create_test_db();
        let mut symbols = uxie::SymbolTable::new();
        symbols.load_header_str("#define FLAG_EXAMPLE 123").unwrap();
        let mut constants = ConstantDb::new();
        constants.load_from_db(db);
        constants.load_decomp_symbols(std::path::Path::new(""), symbols);

        let lexer = Lexer::new(source);
        let mut parser = Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let mut analyzer = Analyzer::with_database(&constants, db);
        analyzer.analyze(&script_file).unwrap();

        let mut lowerer = Lowerer::with_constants(&analyzer.symbols, db, &constants);
        let items = lowerer.lower_script_file(&script_file).unwrap();

        assert_eq!(find_cmd(&items, "CheckFlag").unwrap(), [Arg::Value(123)]);
        assert_eq!(
            find_cmd(&items, "JumpIf").unwrap()[0],
            Arg::Value(ComparisonOperator::Equal as i32)
        );
    }

    #[test]
    fn test_lower_autovar_call_with_comparison() {
        let source = r"
script TestFunc #1:
    if ShowYesNoMenu() == 0 then
        Message 1
    endif
    End
";
        let (script_file, symbols) = parse_and_analyze(source);
        let db = create_test_db();
        let mut lowerer = Lowerer::new(&symbols, db);

        let items = lowerer.lower_script_file(&script_file).unwrap();
        match &items[0] {
            TopLevelItem::Function(ir_func) => {
                let has_yesno = ir_func.instructions.iter().any(
                    |op| matches!(op, IrOpcode::Command { name, .. } if name == "ShowYesNoMenu"),
                );
                assert!(has_yesno, "Should emit ShowYesNoMenu command");

                let has_compare = ir_func.instructions.iter().any(|op| {
                    matches!(op, IrOpcode::Command { name, args }
                        if name == "CompareVarValue"
                        && args.len() == 2
                        && matches!(&args[0], Arg::Value(0x800C))
                        && matches!(&args[1], Arg::Value(0)))
                });
                assert!(
                    has_compare,
                    "Should emit CompareVarValue with VAR_RESULT and 0"
                );
            }
            TopLevelItem::Action(_) => panic!("Expected script"),
        }
    }

    #[test]
    fn test_lower_autovar_in_match() {
        let source = r"
script TestFunc #1:
    match ShowYesNoMenu() with
        case 0:
            Message 1
        case 1:
            Message 2
    endmatch
    End
";
        let (script_file, symbols) = parse_and_analyze(source);
        let db = create_test_db();
        let mut lowerer = Lowerer::new(&symbols, db);

        let items = lowerer.lower_script_file(&script_file).unwrap();
        match &items[0] {
            TopLevelItem::Function(ir_func) => {
                let has_yesno = ir_func.instructions.iter().any(
                    |op| matches!(op, IrOpcode::Command { name, .. } if name == "ShowYesNoMenu"),
                );
                assert!(has_yesno, "Should emit ShowYesNoMenu command");

                let compare_count = ir_func
                    .instructions
                    .iter()
                    .filter(|op| {
                        matches!(op, IrOpcode::Command { name, .. } if name == "CompareVarValue")
                    })
                    .count();
                assert!(
                    compare_count >= 2,
                    "Should have at least 2 CompareVarValue for cases 0 and 1. Got {}",
                    compare_count
                );
            }
            TopLevelItem::Action(_) => panic!("Expected script"),
        }
    }

    #[test]
    fn test_lower_autovar_in_match_emits_once() {
        let source = r"
script TestFunc #1:
    match ShowYesNoMenu() with
        case 0:
            Message 1
        case 1:
            Message 2
        case 2:
            Message 3
    endmatch
    End
";
        let (script_file, symbols) = parse_and_analyze(source);
        let db = create_test_db();
        let mut lowerer = Lowerer::new(&symbols, db);

        let items = lowerer.lower_script_file(&script_file).unwrap();
        match &items[0] {
            TopLevelItem::Function(ir_func) => {
                let yesno_count = ir_func
                    .instructions
                    .iter()
                    .filter(|op| {
                        matches!(op, IrOpcode::Command { name, .. } if name == "ShowYesNoMenu")
                    })
                    .count();
                assert_eq!(
                    yesno_count, 1,
                    "ShowYesNoMenu should be emitted exactly once, got {}",
                    yesno_count
                );

                let compare_count = ir_func
                    .instructions
                    .iter()
                    .filter(|op| {
                        matches!(op, IrOpcode::Command { name, .. } if name == "CompareVarValue")
                    })
                    .count();
                assert!(
                    compare_count >= 3,
                    "Should have at least 3 CompareVarValue for cases 0, 1, 2. Got {}",
                    compare_count
                );
            }
            TopLevelItem::Action(_) => panic!("Expected script"),
        }
    }

    #[test]
    fn test_lower_autovar_call_with_args() {
        let source = r"
script TestFunc #1:
    if AddItem(1, 5) then
        Message 1
    endif
    End
";
        let (script_file, symbols) = parse_and_analyze(source);
        let db = create_test_db();
        let mut lowerer = Lowerer::new(&symbols, db);

        let items = lowerer.lower_script_file(&script_file).unwrap();
        match &items[0] {
            TopLevelItem::Function(ir_func) => {
                let has_add_item = ir_func.instructions.iter().any(|op| {
                    matches!(op, IrOpcode::Command { name, args }
                        if name == "AddItem"
                        && args.len() == 3
                        && matches!(&args[0], Arg::Value(1))
                        && matches!(&args[1], Arg::Value(5))
                        && matches!(&args[2], Arg::Value(0x800C)))
                });
                assert!(
                    has_add_item,
                    "Should emit AddItem with item=1, amount=5, destVarID=VAR_RESULT"
                );

                let has_compare = ir_func.instructions.iter().any(|op| {
                    matches!(op, IrOpcode::Command { name, args }
                        if name == "CompareVarValue"
                        && matches!(&args[0], Arg::Value(0x800C))
                        && matches!(&args[1], Arg::Value(0)))
                });
                assert!(
                    has_compare,
                    "Should emit CompareVarValue with VAR_RESULT and 0"
                );
            }
            TopLevelItem::Action(_) => panic!("Expected script"),
        }
    }

    #[test]
    fn test_lower_autovar_call_on_right_side() {
        let source = r"
script TestFunc #1:
    if 1 == CheckPlayerOnBike() then
        Message 1
    endif
    End
";
        let (script_file, symbols) = parse_and_analyze(source);
        let db = create_test_db();
        let mut lowerer = Lowerer::new(&symbols, db);

        let items = lowerer.lower_script_file(&script_file).unwrap();
        match &items[0] {
            TopLevelItem::Function(ir_func) => {
                let has_check_bike = ir_func.instructions.iter().any(|op| {
                    matches!(op, IrOpcode::Command { name, .. } if name == "CheckPlayerOnBike")
                });
                assert!(has_check_bike, "Should emit CheckPlayerOnBike command");

                let has_compare = ir_func.instructions.iter().any(|op| {
                    matches!(op, IrOpcode::Command { name, args }
                        if name == "CompareVarValue"
                        && args.len() == 2
                        && matches!(&args[0], Arg::Value(0x800C)))
                });
                assert!(has_compare, "Should emit CompareVarValue with VAR_RESULT");
            }
            TopLevelItem::Action(_) => panic!("Expected script"),
        }
    }

    #[test]
    fn test_defaults_can_reference_prior_defaulted_param() {
        let source = r"
alias 0x800C as VAR_RESULT

script TestFunc #1:
    ShowCurrentFloor 1, 2
    End
";
        let (script_file, symbols) = parse_and_analyze(source);
        let db = create_test_db();
        let mut lowerer = Lowerer::new(&symbols, db);

        let items = lowerer.lower_script_file(&script_file).unwrap();
        match &items[0] {
            TopLevelItem::Function(ir_func) => {
                let has_show_current_floor = ir_func.instructions.iter().any(|op| {
                    matches!(op, IrOpcode::Command { name, args }
                        if name == "ShowCurrentFloor"
                        && args.len() == 4
                        && matches!(&args[0], Arg::Value(1))
                        && matches!(&args[1], Arg::Value(2))
                        && matches!(&args[2], Arg::Value(0x800C))
                        && matches!(&args[3], Arg::Value(0x800C)))
                });
                assert!(
                    has_show_current_floor,
                    "ShowCurrentFloor should default both destVarID params to VAR_RESULT"
                );
            }
            TopLevelItem::Action(_) => panic!("Expected script"),
        }
    }

    #[test]
    fn test_lower_match_with_keyword() {
        let source = r"
script TestFunc #1:
    match 0x8000 with
        case 0:
            Message 1
        case 1:
            Message 2
    endmatch
    End
";
        let (script_file, symbols) = parse_and_analyze(source);
        let db = create_test_db();
        let mut lowerer = Lowerer::new(&symbols, db);

        let items = lowerer.lower_script_file(&script_file).unwrap();
        match &items[0] {
            TopLevelItem::Function(ir_func) => {
                let compare_count = ir_func
                    .instructions
                    .iter()
                    .filter(|op| {
                        matches!(op, IrOpcode::Command { name, .. } if name == "CompareVarValue")
                    })
                    .count();
                assert!(
                    compare_count >= 2,
                    "Should have at least 2 CompareVarValue. Got {}",
                    compare_count
                );
            }
            TopLevelItem::Action(_) => panic!("Expected script"),
        }
    }

    #[test]
    fn test_lower_optimized_match_single_calls() {
        let source = r"
script TestFunc #1:
    match 0x8000 with
        case 0:
            Call func_a
        case 1:
            Call func_b
        case 2:
            Call func_c
    endmatch
    End

func_a:
    Return

func_b:
    Return

func_c:
    Return
";
        let (script_file, symbols) = parse_and_analyze(source);
        let db = create_test_db();
        let mut lowerer = Lowerer::new(&symbols, db);

        let items = lowerer.lower_script_file(&script_file).unwrap();
        match &items[0] {
            TopLevelItem::Function(ir_func) => {
                let compare_count = ir_func
                    .instructions
                    .iter()
                    .filter(|op| {
                        matches!(op, IrOpcode::Command { name, .. } if name == "CompareVarValue")
                    })
                    .count();
                assert_eq!(
                    compare_count, 3,
                    "Should have exactly 3 CompareVarValue for optimized match. Got {}",
                    compare_count
                );

                let callif_count = ir_func
                    .instructions
                    .iter()
                    .filter(|op| matches!(op, IrOpcode::Command { name, .. } if name == "CallIf"))
                    .count();
                assert_eq!(
                    callif_count, 3,
                    "Should have exactly 3 CallIf for optimized call match. Got {}",
                    callif_count
                );

                let jumpif_count = ir_func
                    .instructions
                    .iter()
                    .filter(|op| matches!(op, IrOpcode::Command { name, .. } if name == "JumpIf"))
                    .count();
                assert_eq!(
                    jumpif_count, 0,
                    "Call cases should emit CallIf, not JumpIf. Got {}",
                    jumpif_count
                );

                let goto_count = ir_func
                    .instructions
                    .iter()
                    .filter(|op| matches!(op, IrOpcode::Command { name, .. } if name == "Jump"))
                    .count();
                assert_eq!(
                    goto_count, 0,
                    "Optimized match should have no Jump commands. Got {}",
                    goto_count
                );

                let label_count = ir_func
                    .instructions
                    .iter()
                    .filter(|op| matches!(op, IrOpcode::Label(name) if name.starts_with('.')))
                    .count();
                assert_eq!(
                    label_count, 0,
                    "Optimized match should have no generated labels. Got {}",
                    label_count
                );
            }
            TopLevelItem::Action(_) => panic!("Expected script"),
        }
    }

    #[test]
    fn test_lower_optimized_match_single_jumps() {
        let source = r"
script TestFunc #1:
    match 0x8000 with
        case 0:
            Jump label_a
        case 1:
            Jump label_b
        case 2:
            Jump label_c
    endmatch
    End

label_a:
    Return

label_b:
    Return

label_c:
    Return
";
        let (script_file, symbols) = parse_and_analyze(source);
        let db = create_test_db();
        let mut lowerer = Lowerer::new(&symbols, db);

        let items = lowerer.lower_script_file(&script_file).unwrap();
        match &items[0] {
            TopLevelItem::Function(ir_func) => {
                let compare_count = ir_func
                    .instructions
                    .iter()
                    .filter(|op| {
                        matches!(op, IrOpcode::Command { name, .. } if name == "CompareVarValue")
                    })
                    .count();
                assert_eq!(
                    compare_count, 3,
                    "Should have exactly 3 CompareVarValue for optimized jump match. Got {}",
                    compare_count
                );

                let gotoif_count = ir_func
                    .instructions
                    .iter()
                    .filter(|op| matches!(op, IrOpcode::Command { name, .. } if name == "JumpIf"))
                    .count();
                assert_eq!(
                    gotoif_count, 3,
                    "Should have exactly 3 JumpIf for optimized jump match. Got {}",
                    gotoif_count
                );

                let goto_count = ir_func
                    .instructions
                    .iter()
                    .filter(|op| matches!(op, IrOpcode::Command { name, .. } if name == "Jump"))
                    .count();
                assert_eq!(
                    goto_count, 0,
                    "Optimized jump match should have no Jump commands. Got {}",
                    goto_count
                );

                let label_count = ir_func
                    .instructions
                    .iter()
                    .filter(|op| matches!(op, IrOpcode::Label(name) if name.starts_with('.')))
                    .count();
                assert_eq!(
                    label_count, 0,
                    "Optimized jump match should have no generated labels. Got {}",
                    label_count
                );
            }
            TopLevelItem::Action(_) => panic!("Expected script"),
        }
    }

    #[test]
    fn test_lower_mixed_match_per_case_optimization() {
        let source = r"
script TestFunc #1:
    match 0x8000 with
        case 0:
            Call func_a
        case 1:
            Message 1
            Message 2
        case 2:
            Call func_b
    endmatch
    End

func_a:
    Return

func_b:
    Return
";
        let (script_file, symbols) = parse_and_analyze(source);
        let db = create_test_db();
        let mut lowerer = Lowerer::new(&symbols, db);

        let items = lowerer.lower_script_file(&script_file).unwrap();
        match &items[0] {
            TopLevelItem::Function(ir_func) => {
                let callif_count = ir_func
                    .instructions
                    .iter()
                    .filter(|op| matches!(op, IrOpcode::Command { name, .. } if name == "CallIf"))
                    .count();
                assert_eq!(
                    callif_count, 2,
                    "Should have 2 optimized CallIf for the call cases. Got {}",
                    callif_count
                );

                let jumpif_count = ir_func
                    .instructions
                    .iter()
                    .filter(|op| matches!(op, IrOpcode::Command { name, .. } if name == "JumpIf"))
                    .count();
                assert_eq!(
                    jumpif_count, 1,
                    "Non-optimized Message case should emit 1 standard JumpIf. Got {}",
                    jumpif_count
                );

                let goto_count = ir_func
                    .instructions
                    .iter()
                    .filter(|op| matches!(op, IrOpcode::Command { name, .. } if name == "Jump"))
                    .count();
                assert!(
                    goto_count >= 1,
                    "Non-optimized case should have at least 1 Jump. Got {}",
                    goto_count
                );

                let message_count = ir_func
                    .instructions
                    .iter()
                    .filter(|op| matches!(op, IrOpcode::Command { name, .. } if name == "Message"))
                    .count();
                assert_eq!(message_count, 2, "Should have 2 Message commands");
            }
            TopLevelItem::Action(_) => panic!("Expected script"),
        }
    }

    #[test]
    fn test_lower_condition_identifier() {
        let source = r"
script TestFunc #1:
    CompareVarValue 0x8000, 5
    JumpIf EQUAL, some_label
    End
some_label:
    Return
";
        let (script_file, symbols) = parse_and_analyze(source);
        let db = create_test_db();
        let mut lowerer = Lowerer::new(&symbols, db);

        let items = lowerer.lower_script_file(&script_file).unwrap();
        match &items[0] {
            TopLevelItem::Function(ir_func) => {
                let has_jumpif_equal = ir_func.instructions.iter().any(|op| {
                    matches!(op, IrOpcode::Command { name, args }
                        if name == "JumpIf"
                        && args.len() == 2
                        && matches!(&args[0], Arg::Value(1)))
                });
                assert!(
                    has_jumpif_equal,
                    "JumpIf should have condition value 1 (EQUAL)"
                );
            }
            TopLevelItem::Action(_) => panic!("Expected script"),
        }
    }

    #[test]
    fn test_lower_all_condition_identifiers() {
        let source = r"
script TestFunc #1:
    CompareVarValue 0x8000, 5
    JumpIf LESS, label1
    JumpIf EQUAL, label2
    JumpIf GREATER, label3
    JumpIf LESS_EQUAL, label4
    JumpIf GREATER_EQUAL, label5
    JumpIf DIFFERENT, label6
    End
label1:
label2:
label3:
label4:
label5:
label6:
    Return
";
        let (script_file, symbols) = parse_and_analyze(source);
        let db = create_test_db();
        let mut lowerer = Lowerer::new(&symbols, db);

        let items = lowerer.lower_script_file(&script_file).unwrap();
        match &items[0] {
            TopLevelItem::Function(ir_func) => {
                let jumpif_conditions: Vec<i32> = ir_func
                    .instructions
                    .iter()
                    .filter_map(|op| {
                        if let IrOpcode::Command { name, args } = op
                            && name == "JumpIf"
                            && !args.is_empty()
                            && let Arg::Value(v) = &args[0]
                        {
                            return Some(*v);
                        }
                        None
                    })
                    .collect();

                assert_eq!(jumpif_conditions, vec![0, 1, 2, 3, 4, 5]);
            }
            TopLevelItem::Action(_) => panic!("Expected script"),
        }
    }

    #[test]
    fn test_macro_condition_with_constants() {
        let db = create_test_db();
        let mut constants = crate::database::ConstantDb::new();
        constants.load_from_db(db);

        let source = r"
script Test #1:
    CompareVar 0x8000, 100
    End
";
        let (script_file, symbols) = parse_and_analyze(source);
        let mut lowerer = Lowerer::with_constants(&symbols, db, &constants);

        let items = lowerer.lower_script_file(&script_file).unwrap();
        match &items[0] {
            TopLevelItem::Function(ir_func) => {
                let first_cmd = ir_func.instructions.iter().find(|op| {
                    matches!(op, IrOpcode::Command { name, .. } if name == "CompareVarToValue")
                });
                assert!(
                    first_cmd.is_some(),
                    "CompareVar with value < VARS_START should expand to CompareVarToValue. Got: {:?}",
                    ir_func.instructions
                );
            }
            TopLevelItem::Action(_) => panic!("Expected script"),
        }
    }

    #[test]
    fn test_macro_condition_with_var_reference() {
        let db = create_test_db();
        let mut constants = crate::database::ConstantDb::new();
        constants.load_from_db(db);
        let mut symbols = uxie::SymbolTable::new();
        symbols
            .load_database_var_flag_constants(crate::database::DatabaseV2::test_platinum_path())
            .unwrap();
        constants.load_dspre_symbols(symbols);

        let source = r"
script Test #1:
    CompareVar 0x8000, 0x8001
    End
";
        let (script_file, symbols) = parse_and_analyze(source);
        let mut lowerer = Lowerer::with_constants(&symbols, db, &constants);

        let items = lowerer.lower_script_file(&script_file).unwrap();
        match &items[0] {
            TopLevelItem::Function(ir_func) => {
                let first_cmd = ir_func.instructions.iter().find(
                    |op| matches!(op, IrOpcode::Command { name, .. } if name == "CompareVarToVar"),
                );
                assert!(
                    first_cmd.is_some(),
                    "CompareVar with value >= VARS_START should expand to CompareVarToVar. Got: {:?}",
                    ir_func.instructions
                );
            }
            TopLevelItem::Action(_) => panic!("Expected script"),
        }
    }

    #[test]
    fn test_nested_macro_expansion_gotoifge() {
        let db = create_test_db();
        let mut constants = crate::database::ConstantDb::new();
        constants.load_from_db(db);

        let source = r"
script Test #1:
    GoToIfGe 0x8000, 100, TestLabel
TestLabel:
    End
";
        let (script_file, symbols) = parse_and_analyze(source);
        let mut lowerer = Lowerer::with_constants(&symbols, db, &constants);

        let result = lowerer.lower_script_file(&script_file);
        assert!(
            result.is_ok(),
            "GoToIfGe with literal value should compile successfully. Error: {:?}",
            result.err()
        );

        let items = result.unwrap();
        match &items[0] {
            TopLevelItem::Function(ir_func) => {
                let has_compare_to_value = ir_func.instructions.iter().any(
                    |op| matches!(op, IrOpcode::Command { name, .. } if name == "CompareVarToValue"),
                );
                assert!(
                    has_compare_to_value,
                    "GoToIfGe with value < VARS_START should expand through CompareVar to CompareVarToValue. Got: {:?}",
                    ir_func.instructions
                );
            }
            TopLevelItem::Action(_) => panic!("Expected script"),
        }
    }

    #[test]
    fn test_nested_macro_expansion_gotoifinrange_with_incrementing_expression() {
        let db = create_test_db();
        let mut constants = crate::database::ConstantDb::new();
        constants.load_from_db(db);

        let source = r"
script Test #1:
    GoToIfInRange 0x8000, 80, 85, TestLabel
TestLabel:
    End
";
        let (script_file, symbols) = parse_and_analyze(source);
        let mut lowerer = Lowerer::with_constants(&symbols, db, &constants);

        let result = lowerer.lower_script_file(&script_file);
        assert!(
            result.is_ok(),
            "GoToIfInRange with recursive $lower + 1 expansion should compile successfully. Error: {:?}",
            result.err()
        );

        let items = result.unwrap();
        match &items[0] {
            TopLevelItem::Function(ir_func) => {
                let compare_values: Vec<i32> = ir_func
                    .instructions
                    .iter()
                    .filter_map(|op| match op {
                        IrOpcode::Command { name, args }
                            if name == "CompareVarToValue" && args.len() >= 2 =>
                        {
                            match &args[1] {
                                Arg::Value(v) => Some(*v),
                                Arg::Pointer(_) => None,
                            }
                        }
                        _ => None,
                    })
                    .collect();

                assert_eq!(
                    compare_values,
                    vec![80, 81, 82, 83, 84, 85],
                    "GoToIfInRange should evaluate incremented macro arguments at compile time"
                );
            }
            TopLevelItem::Action(_) => panic!("Expected script"),
        }
    }

    #[test]
    fn test_resolve_arg_to_int_supports_infix_macro_expressions() {
        let db = create_test_db();
        let constants = crate::database::ConstantDb::new();
        let (_, symbols) = parse_and_analyze(
            r"
script Test #1:
    End
",
        );
        let lowerer = Lowerer::with_constants(&symbols, db, &constants);

        let expr = Expression {
            node: ExpressionKind::Infix {
                left: Box::new(Expression {
                    node: ExpressionKind::Number(80),
                    span: 0..0,
                }),
                operator: TokenType::Plus,
                right: Box::new(Expression {
                    node: ExpressionKind::Number(1),
                    span: 0..0,
                }),
            },
            span: 0..0,
        };

        let resolved = lowerer.resolve_arg_to_int(&expr).unwrap();
        assert_eq!(resolved, 81);
    }

    #[test]
    fn test_nested_macro_with_named_constant() {
        use std::path::Path;

        let db = crate::database::DatabaseV2::test_platinum();
        let mut constants = crate::database::ConstantDb::new();
        constants.load_from_db(db);

        let decomp_root = Path::new("C:/dev/pokeplatinum");
        if !decomp_root.exists() {
            return;
        }
        let _ = constants.load_decomp_project(decomp_root);

        let required_constants = ["TRAINER_CARD_LEVEL_GOLD"];
        if required_constants
            .iter()
            .any(|name| constants.get(name).is_none())
        {
            return;
        }

        let source = r"
script Test #1:
    GoToIfGe 0x800C, TRAINER_CARD_LEVEL_GOLD, TestLabel
TestLabel:
    End
";
        let lexer = crate::compiler::Lexer::new(source);
        let mut parser = crate::compiler::Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let mut analyzer = crate::compiler::Analyzer::with_database(&constants, db);
        analyzer.analyze(&script_file).unwrap();

        let mut lowerer = Lowerer::with_constants(&analyzer.symbols, db, &constants);

        let result = lowerer.lower_script_file(&script_file);
        assert!(
            result.is_ok(),
            "GoToIfGe with named constant should compile successfully. Error: {:?}",
            result.err()
        );
    }

    #[test]
    fn test_nested_macro_with_var_constant() {
        use std::path::Path;

        let db = crate::database::DatabaseV2::test_platinum();
        let mut constants = crate::database::ConstantDb::new();
        constants.load_from_db(db);

        let decomp_root = Path::new("C:/dev/pokeplatinum");
        if !decomp_root.exists() {
            return;
        }
        let _ = constants.load_decomp_project(decomp_root);

        let required_constants = ["VAR_ELEVATOR_FLOORS_ABOVE"];
        if required_constants
            .iter()
            .any(|name| constants.get(name).is_none())
        {
            return;
        }

        // VAR_ELEVATOR_FLOORS_ABOVE = 16590 (0x40CE) which is >= VARS_START (0x4000)
        // So this should expand to CompareVarToVar
        let source = r"
script Test #1:
    GoToIfEq VAR_ELEVATOR_FLOORS_ABOVE, 3, TestLabel
TestLabel:
    End
";
        let lexer = crate::compiler::Lexer::new(source);
        let mut parser = crate::compiler::Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let mut analyzer = crate::compiler::Analyzer::with_database(&constants, db);
        analyzer.analyze(&script_file).unwrap();

        let mut lowerer = Lowerer::with_constants(&analyzer.symbols, db, &constants);

        let result = lowerer.lower_script_file(&script_file);
        assert!(
            result.is_ok(),
            "GoToIfEq with VAR constant should compile successfully. Error: {:?}",
            result.err()
        );
    }

    #[test]
    fn test_compile_scripts_common() {
        use std::path::Path;

        let db = crate::database::DatabaseV2::test_platinum();
        let mut constants = crate::database::ConstantDb::new();
        constants.load_from_db(db);

        let decomp_root = Path::new("C:/dev/pokeplatinum");
        if !decomp_root.exists() {
            return; // Skip if decomp not available
        }
        let _ = constants.load_decomp_project(decomp_root);

        let script_path = decomp_root.join("res/field/scripts/scripts_common.s");
        if !script_path.exists() {
            return;
        }

        let source = std::fs::read_to_string(&script_path).unwrap();
        let transpiled = crate::transpiler::decomp::transpile(&source, Some(db), None)
            .expect("decomp transpile should succeed");

        let lexer = crate::compiler::Lexer::new(&transpiled.source);
        let mut parser = crate::compiler::Parser::new(lexer);
        let script_file = match parser.parse_script_file() {
            Ok(f) => f,
            Err(e) => panic!("Parse error: {:?}", e),
        };

        let mut analyzer = crate::compiler::Analyzer::with_database(&constants, db);
        if let Err(e) = analyzer.analyze(&script_file) {
            panic!("Analysis error: {:?}", e);
        }

        let mut lowerer = Lowerer::with_constants(&analyzer.symbols, db, &constants);
        let result = lowerer.lower_script_file(&script_file);
        assert!(
            result.is_ok(),
            "scripts_common.s should compile successfully. Error: {:?}",
            result.err()
        );
    }

    /// Checks stored message text after parsing, analysis, lowering, and flushing.
    #[test]
    fn formatted_message_layout_reaches_archive() {
        let db = create_test_db();
        let constants = ConstantDb::new();
        let long_line = "hello ".repeat(20).trim_end().to_string();
        let wide_source = format!("format(\"Top\nBottom\n{long_line}\")");
        let wide_expected = uxie::format_message(&format!(r"Top\nBottom\f{long_line}")).unwrap();
        let cases = [
            ("format(\"Hello\")", r"Hello\r"),
            ("format(\"\")", r"\r"),
            ("format(\"\n \t\n\")", r"\r"),
            (
                "format(\"First\n    Second\n    Third\n    Fourth\n\n    New\n    Last\")",
                r"First\nSecond\fThird\fFourth\rNew\nLast\r",
            ),
            (
                "format(\"\n\n    First\n    Second\n \t\n\n    New\n\n\")",
                r"First\nSecond\rNew\r",
            ),
            (
                "format(\"First\\n\n    Second\\f\n    Third\\r\n    New\n    Last\")",
                r"First\nSecond\fThird\rNew\nLast\r",
            ),
            (
                "format(\"First\n    \\rNew\n    Last\")",
                r"First\rNew\nLast\r",
            ),
            ("format(\"First\\n\n\n    Second\")", r"First\nSecond\r"),
            ("format(\"First\\r\")", r"First\r"),
            ("format(\"First\\nSecond\\f\")", r"First\nSecond\f"),
            (
                "format(\"\r\n    First\r\n    Second\r\n\r\n    New\r\n\")",
                r"First\nSecond\rNew\r",
            ),
            ("\"First\n    Second\"", "First Second"),
            ("\"First\\r\n    Second\"", r"First\r Second"),
            ("\"First\n\n    Second\"", "First  Second"),
            (&wide_source, &wide_expected),
        ];
        for (argument, expected) in cases {
            let temp = tempfile::tempdir().unwrap();
            let archives = temp.path().join("expanded/textArchives");
            std::fs::create_dir_all(&archives).unwrap();
            std::fs::write(archives.join("0001.json"), r#"{"key":0,"messages":[]}"#).unwrap();
            let workspace = Arc::new(uxie::Workspace::new(
                temp.path().to_path_buf(),
                uxie::game::Game::Platinum,
            ));
            let project = project_for_workspace(workspace.clone());
            let source = format!("script Test #1:\n    MessageFromBank 1, {argument}\n    End\n");
            let ast = Parser::new(Lexer::new(&source))
                .parse_script_file()
                .unwrap();
            let mut analyzer = Analyzer::with_database(&constants, db);
            analyzer.analyze(&ast).unwrap();
            let mut lowerer =
                Lowerer::for_file(&analyzer.symbols, &project, &constants, "test".to_string());
            lowerer.lower_script_file(&ast).unwrap();
            workspace.flush_pending_messages().unwrap();

            // A fresh workspace reads the archive on disk, not the session cache.
            let reopened =
                uxie::Workspace::new(temp.path().to_path_buf(), uxie::game::Game::Platinum);
            assert_eq!(
                reopened.read_message(1, 0).as_deref(),
                Some(expected),
                "{argument}",
            );
            if argument == wide_source {
                let warning = analyzer
                    .warnings
                    .iter()
                    .find(|warning| {
                        matches!(
                            warning,
                            crate::compiler::CompileWarning::MessageLineTooLong { .. }
                        )
                    })
                    .expect("wide source line should produce a warning");
                assert_eq!(&source[warning.span()], long_line);
                let after_scroll = expected.strip_prefix(r"Top\nBottom\f").unwrap();
                let first_break = after_scroll.find('\\').unwrap();
                assert!(after_scroll[first_break..].starts_with(r"\r"));
                assert_eq!(
                    after_scroll
                        .replace(r"\n", " ")
                        .replace(r"\r", " ")
                        .split_whitespace()
                        .collect::<Vec<_>>(),
                    long_line.split_whitespace().collect::<Vec<_>>(),
                );
            } else {
                assert!(analyzer.warnings.is_empty(), "{argument}");
            }
        }
    }

    /// The game reads all texts of a menu entry from the archive its menu was started
    /// with, so inline text stored anywhere else shows the wrong message.
    #[test]
    fn inline_menu_texts_go_to_the_archive_their_menu_reads() {
        let cases = [
            (
                DatabaseV2::test_platinum(),
                uxie::game::Game::Platinum,
                361,
                r#"
script Test #1:
    InitLocalTextMenu 1, 1, 0, 1, 0x800C
    AddMenuEntryImm "script 1", 0
    AddMenuEntry "script 2", 1
    InitGlobalTextMenu 1, 1, 0, 1, 0x800C
    AddMenuEntryImm "shared 1", 0
    Message "script 3"
    AddMenuEntry "shared 2", 1
    InitLocalTextListMenu 1, 1, 0, 1, 0x800C
    AddListMenuEntry "script 4", "script 5", 0
    InitGlobalTextListMenu 1, 1, 0, 1, 0x800C
    AddListMenuEntry "shared 3", "shared 4", 0
    End
"#,
            ),
            (
                DatabaseV2::test_hgss(),
                uxie::game::Game::HeartGold,
                191,
                r#"
script Test #1:
    Call StartMenu
    MenuItemAdd "script 1", "script 2", 0
    MenuExec
    End
StartMenu:
    MenuInit 1, 1, 0, 1, 0x800C
    Return
    MenuInitStdGmm 1, 1, 0, 1, 0x800C
    MenuItemAdd "shared 1", "shared 2", 0
    ScrCmd_065 1, 1, 0, 1, 0x800C
    ScrCmd_066 "script 3", 0
    ScrCmd_064 1, 1, 0, 1, 0x800C
    ScrCmd_066 "shared 3", 0
    ScrCmd_069 1, 1, 0, 1, 0x800C
    ScrCmd_070 "script 4", "script 5", 0
    ScrCmd_068 1, 1, 0, 1, 0x800C
    ScrCmd_070 "shared 4", 255, 0
    End
"#,
            ),
        ];
        for (db, game, shared_archive, source) in cases {
            let mut constants = ConstantDb::new();
            constants.load_from_db(db);
            let file = Parser::new(Lexer::new(source)).parse_script_file().unwrap();
            let mut analyzer = Analyzer::with_database(&constants, db);
            analyzer.analyze(&file).unwrap();
            let (_temp, workspace) = workspace_with_archives(game, &[1, shared_archive]);
            let project = project_for_workspace(workspace.clone());
            Lowerer::for_file(&analyzer.symbols, &project, &constants, "0001".to_string())
                .lower_script_file(&file)
                .unwrap();

            let texts = |archive| -> Vec<_> {
                (0..)
                    .map_while(|index| workspace.read_message(archive, index))
                    .collect()
            };
            assert_eq!(
                texts(1),
                ["script 1", "script 2", "script 3", "script 4", "script 5"]
            );
            assert_eq!(
                texts(shared_archive),
                ["shared 1", "shared 2", "shared 3", "shared 4"]
            );
        }
    }

    #[test]
    fn test_message_from_bank_string_literal_uses_explicit_archive() {
        // Regression: MessageFromBank 1, "text" was ignoring the archive argument
        // and writing to the script file's default archive instead.
        use std::fs;
        use std::sync::Arc;

        let db = crate::database::DatabaseV2::test_platinum();
        let mut constants = crate::database::ConstantDb::new();
        constants.load_from_db(db);

        // Set up a minimal DSPRE project tree with only archive 1 on disk.
        // The source stem "test_script" has no script→archive mapping,
        // so the default fallback would fail — only the dynamic override from
        // the text_archive argument (1) should make this compile.
        let temp_dir = {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            std::env::temp_dir().join(format!("rotom_msgfrombank_test_{}", now))
        };
        let archives_dir = temp_dir.join("expanded/textArchives");
        fs::create_dir_all(&archives_dir).unwrap();
        fs::write(archives_dir.join("0001.json"), r#"{"key":0,"messages":[]}"#).unwrap();

        let workspace = Arc::new(uxie::Workspace::new(
            temp_dir.clone(),
            uxie::game::Game::Platinum,
        ));

        let source = r#"
script Test #1:
    MessageFromBank 1, "hello world"
    End
"#;
        let lexer = crate::compiler::Lexer::new(source);
        let mut parser = crate::compiler::Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let mut analyzer = crate::compiler::Analyzer::with_database(&constants, db);
        analyzer.analyze(&script_file).unwrap();

        let project = project_for_workspace(workspace.clone());
        let mut lowerer = Lowerer::for_file(
            &analyzer.symbols,
            &project,
            &constants,
            "test_script".to_string(),
        );

        let result = lowerer.lower_script_file(&script_file);
        fs::remove_dir_all(&temp_dir).ok();

        assert!(
            result.is_ok(),
            "MessageFromBank with explicit archive should compile: {:?}",
            result.err()
        );
        assert_eq!(
            workspace.read_message(1, 0),
            Some("hello world".to_string()),
            "text should be written to the explicitly specified archive 1"
        );
    }

    #[test]
    fn test_callif_macro_with_named_constant() {
        use std::path::Path;

        let db = crate::database::DatabaseV2::test_platinum();
        let mut constants = crate::database::ConstantDb::new();
        constants.load_from_db(db);

        let decomp_root = Path::new("C:/dev/pokeplatinum");
        if !decomp_root.exists() {
            return;
        }
        let _ = constants.load_decomp_project(decomp_root);

        let required_constants = ["VAR_RESULT", "TRAINER_CARD_LEVEL_GOLD"];
        if required_constants
            .iter()
            .any(|name| constants.get(name).is_none())
        {
            return;
        }

        // Test CallIfGe with TRAINER_CARD_LEVEL_GOLD (value 4, which is < VARS_START)
        let source = r"
script Test #1:
    CallIfGe VAR_RESULT, TRAINER_CARD_LEVEL_GOLD, TestLabel
    CallIfLt VAR_RESULT, TRAINER_CARD_LEVEL_GOLD, TestLabel
TestLabel:
    End
";
        let lexer = crate::compiler::Lexer::new(source);
        let mut parser = crate::compiler::Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let mut analyzer = crate::compiler::Analyzer::with_database(&constants, db);
        analyzer.analyze(&script_file).unwrap();

        let mut lowerer = Lowerer::with_constants(&analyzer.symbols, db, &constants);

        let result = lowerer.lower_script_file(&script_file);
        assert!(
            result.is_ok(),
            "CallIfGe/CallIfLt with named constant should compile successfully. Error: {:?}",
            result.err()
        );
    }
}
