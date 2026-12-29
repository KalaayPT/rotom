use std::{collections::HashMap, ops::Range};

use crate::database::{
    Command, ComparisonOperator, ConstantDb, DatabaseV2, GameFamily, ParamDef, ParamType,
    ResolvedCommandShape,
};

use super::{
    ast::{
        Expression, ExpressionKind, MenuConfig, MenuEntry, ScriptFile, ScriptHeader, Statement,
        StatementKind, format_string_segments,
    },
    diagnostic::{CompileError, CompileWarning, ParseResult, analysis_error},
};

#[derive(Debug, Clone)]
pub enum SymbolType {
    Function,
    Action,
    Label,
    Variable(i32),
    Constant(i32),
}

#[derive(Debug, Clone)]
pub struct SymbolTable {
    scopes: Vec<HashMap<String, (SymbolType, Range<usize>)>>,
}

impl Default for SymbolTable {
    fn default() -> Self {
        Self::new()
    }
}

impl SymbolTable {
    pub fn new() -> SymbolTable {
        SymbolTable {
            scopes: vec![HashMap::new()],
        }
    }
    pub fn enter_scope(&mut self) {
        self.scopes.push(HashMap::new());
    }
    pub fn exit_scope(&mut self) {
        if self.scopes.len() > 1 {
            self.scopes.pop();
        }
    }
    pub fn define_global(
        &mut self,
        name: String,
        kind: SymbolType,
        span: Range<usize>,
    ) -> ParseResult<()> {
        if let Some((existing_kind, original_span)) = self.scopes[0].get(&name) {
            // Allow user definitions to shadow database constants
            if matches!(existing_kind, SymbolType::Constant(_)) {
                // Overwrite the constant with the user's definition
                self.scopes[0].insert(name, (kind, span));
                return Ok(());
            }
            return Err(analysis_error(
                span,
                format!(
                    "Symbol '{}' is already defined globally. (Previous definition at {:?})",
                    name, original_span
                ),
            ));
        }
        self.scopes[0].insert(name, (kind, span));
        Ok(())
    }
    pub fn define_alias(
        &mut self,
        name: String,
        value: i32,
        span: Range<usize>,
    ) -> ParseResult<()> {
        if matches!(
            self.resolve(&name),
            Some(SymbolType::Function | SymbolType::Action | SymbolType::Label)
        ) {
            return Err(analysis_error(
                span,
                format!(
                    "Alias '{}' conflicts with an existing non-alias symbol",
                    name
                ),
            ));
        }

        self.scopes[0].insert(name, (SymbolType::Variable(value), span));
        Ok(())
    }
    pub fn define_scoped(
        &mut self,
        name: String,
        kind: SymbolType,
        span: Range<usize>,
    ) -> Result<(), CompileError> {
        let current_scope = self.scopes.last_mut().expect(
            "scopes is never empty; initialized with one element and protected by exit_scope guard",
        );

        if let Some((_, original_span)) = current_scope.get(&name) {
            return Err(analysis_error(
                span,
                format!(
                    "Symbol '{}' is already defined in this scope. (Previous definition at {:?})",
                    name, original_span
                ),
            ));
        }

        current_scope.insert(name, (kind, span));
        Ok(())
    }
    pub fn resolve(&self, name: &str) -> Option<&SymbolType> {
        for scope in self.scopes.iter().rev() {
            if let Some((kind, _)) = scope.get(name) {
                return Some(kind);
            }
        }
        None
    }
}

pub struct Analyzer<'a> {
    pub symbols: SymbolTable,
    pub warnings: Vec<CompileWarning>,
    constants: Option<&'a ConstantDb>,
    database: Option<&'a DatabaseV2>,
    loop_depth: u32,
    alias_definitions: Vec<AliasDefinition>,
}

struct AliasDefinition {
    name: String,
    span: Range<usize>,
    referenced: bool,
}

impl Default for Analyzer<'_> {
    fn default() -> Self {
        Self::new()
    }
}

impl<'a> Analyzer<'a> {
    /// Create an analyzer without project constants or a command database.
    pub fn new() -> Analyzer<'a> {
        Analyzer {
            symbols: SymbolTable::new(),
            warnings: Vec::new(),
            constants: None,
            database: None,
            loop_depth: 0,
            alias_definitions: Vec::new(),
        }
    }

    /// Create an analyzer with a constants database
    pub fn with_constants(constants: &'a ConstantDb) -> Analyzer<'a> {
        Analyzer {
            symbols: SymbolTable::new(),
            warnings: Vec::new(),
            constants: Some(constants),
            database: None,
            loop_depth: 0,
            alias_definitions: Vec::new(),
        }
    }

    /// Create an analyzer with both constants and command database for full validation
    pub fn with_database(constants: &'a ConstantDb, database: &'a DatabaseV2) -> Analyzer<'a> {
        Analyzer {
            symbols: SymbolTable::new(),
            warnings: Vec::new(),
            constants: Some(constants),
            database: Some(database),
            loop_depth: 0,
            alias_definitions: Vec::new(),
        }
    }

    /// Analyze one parsed script and collect its symbols and diagnostics.
    pub fn analyze(&mut self, file: &ScriptFile) -> ParseResult<()> {
        self.warnings.clear();
        self.alias_definitions.clear();

        for item in &file.items {
            match &item.node {
                StatementKind::Function { .. } => {
                    self.register_function_names(item)?;
                }
                StatementKind::Action { .. } => {
                    self.register_action_name(item)?;
                }
                _ => {}
            }
        }
        for item in &file.items {
            match &item.node {
                StatementKind::AliasStatement { .. } => {
                    self.register_alias(item)?;
                }
                StatementKind::Function { body, .. } => {
                    self.validate_function_body(body)?;
                }
                StatementKind::Action { body, .. } => {
                    self.validate_action_body(body)?;
                }
                _ => {}
            }
        }
        self.check_slots(file)?;
        self.collect_alias_references(file);
        self.warn_unused_aliases();
        Ok(())
    }

    /// Register only the file's aliases, for resolving slots without analyzing the file.
    ///
    /// Aliases that don't resolve are left out; analyzing the file reports them.
    pub fn register_aliases(&mut self, file: &ScriptFile) {
        for alias in &file.aliases {
            let _ = self.register_alias(alias);
        }
    }

    /// List a header's slots, using the constants and aliases known so far.
    pub fn resolve_slots(&self, header: &ScriptHeader) -> ParseResult<Vec<u32>> {
        header.resolve_slots(|slot| self.resolve_expression_to_int(slot))
    }

    /// Check that every slot resolves, and warn about the slots no script fills.
    fn check_slots(&mut self, file: &ScriptFile) -> ParseResult<()> {
        // Collect (1-based slot id, function span) for every public header.
        let mut slots: Vec<(u32, std::ops::Range<usize>)> = Vec::new();
        for item in &file.items {
            let StatementKind::Function { headers, .. } = &item.node else {
                continue;
            };
            for header in headers {
                let resolved = self.resolve_slots(header)?;
                slots.extend(resolved.into_iter().map(|id| (id, item.span.clone())));
            }
        }

        slots.sort_by_key(|(id, _)| *id);
        slots.dedup_by_key(|(id, _)| *id);

        // Slots must form [1, 2, 3, …]. Warn for each missing entry.
        for (i, (slot_id, span)) in slots.iter().enumerate() {
            let expected = i as u32 + 1;
            for missing in expected..*slot_id {
                self.warnings.push(CompileWarning::MissingSlot {
                    slot: missing,
                    span: span.clone(),
                });
            }
        }
        Ok(())
    }

    fn register_alias(&mut self, stmt: &Statement) -> ParseResult<()> {
        if let StatementKind::AliasStatement { name, value } = &stmt.node {
            let id = self.resolve_expression_to_int(value)?;
            if let Some(previous) = self
                .alias_definitions
                .iter()
                .rev()
                .find(|definition| definition.name == *name)
            {
                self.warnings.push(CompileWarning::ShadowedAlias {
                    name: name.clone(),
                    span: stmt.span.clone(),
                    previous_span: previous.span.clone(),
                });
            }
            self.alias_definitions.push(AliasDefinition {
                name: name.clone(),
                span: stmt.span.clone(),
                referenced: false,
            });
            self.symbols
                .define_alias(name.clone(), id, stmt.span.clone())?;
        }
        Ok(())
    }

    fn collect_alias_references(&mut self, file: &ScriptFile) {
        for definition in &mut self.alias_definitions {
            definition.referenced = false;
        }
        for item in &file.items {
            if let StatementKind::Function { headers, .. } = &item.node {
                for slot in headers.iter().flat_map(ScriptHeader::slot_expressions) {
                    self.collect_alias_references_in_expression(slot);
                }
            }
            self.collect_alias_references_in_statement(item);
        }
    }

    fn collect_alias_references_in_statement(&mut self, stmt: &Statement) {
        match &stmt.node {
            StatementKind::AliasStatement { value, .. } => {
                self.collect_alias_references_in_expression(value);
            }
            StatementKind::Function { body, .. } | StatementKind::Action { body, .. } => {
                for stmt in body {
                    self.collect_alias_references_in_statement(stmt);
                }
            }
            StatementKind::IfStatement {
                condition,
                body,
                elseblock,
            } => {
                self.collect_alias_references_in_expression(condition);
                for stmt in body {
                    self.collect_alias_references_in_statement(stmt);
                }
                if let Some(elseblock) = elseblock {
                    for stmt in elseblock {
                        self.collect_alias_references_in_statement(stmt);
                    }
                }
            }
            StatementKind::WhileStatement { condition, body } => {
                self.collect_alias_references_in_expression(condition);
                for stmt in body {
                    self.collect_alias_references_in_statement(stmt);
                }
            }
            StatementKind::MatchStatement {
                subject,
                cases,
                default,
            } => {
                self.collect_alias_references_in_expression(subject);
                for case in cases {
                    for value in &case.values {
                        self.collect_alias_references_in_expression(value);
                    }
                    for stmt in &case.body {
                        self.collect_alias_references_in_statement(stmt);
                    }
                }
                if let Some(default) = default {
                    for stmt in default {
                        self.collect_alias_references_in_statement(stmt);
                    }
                }
            }
            StatementKind::ScriptCommand { args, .. } => {
                for arg in args {
                    self.collect_alias_references_in_expression(arg);
                }
            }
            StatementKind::Jump(expr) => self.collect_alias_references_in_expression(expr),
            StatementKind::MenuBuilder {
                entries, config, ..
            } => {
                for entry in entries {
                    self.collect_alias_references_in_expression(&entry.label);
                    if let Some(hover) = &entry.hover {
                        self.collect_alias_references_in_expression(hover);
                    }
                    self.collect_alias_references_in_expression(&entry.target);
                }
                if let Some((x, y)) = &config.position {
                    self.collect_alias_references_in_expression(x);
                    self.collect_alias_references_in_expression(y);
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
                    self.collect_alias_references_in_expression(expr);
                }
                if let Some(cancel) = &config.cancel {
                    self.collect_alias_references_in_expression(cancel);
                }
            }
            StatementKind::Label(_)
            | StatementKind::Break
            | StatementKind::Return
            | StatementKind::End
            | StatementKind::EndMovement
            | StatementKind::Include { .. }
            | StatementKind::Define { .. }
            | StatementKind::Error => {}
        }
    }

    /// Records aliases used in `expr` as referenced, including in nested expressions.
    fn collect_alias_references_in_expression(&mut self, expr: &Expression) {
        match &expr.node {
            ExpressionKind::Identifier(name) | ExpressionKind::Label(name) => {
                for definition in &mut self.alias_definitions {
                    if definition.name == *name {
                        definition.referenced = true;
                    }
                }
            }
            ExpressionKind::Prefix { id, .. } => self.collect_alias_references_in_expression(id),
            ExpressionKind::Infix { left, right, .. } => {
                self.collect_alias_references_in_expression(left);
                self.collect_alias_references_in_expression(right);
            }
            ExpressionKind::Call {
                function,
                args,
                destination,
            } => {
                self.collect_alias_references_in_expression(function);
                for arg in args {
                    self.collect_alias_references_in_expression(arg);
                }
                if let Some(destination) = destination {
                    self.collect_alias_references_in_expression(destination);
                }
            }
            ExpressionKind::InlineAction { body } => {
                for stmt in body {
                    self.collect_alias_references_in_statement(stmt);
                }
            }
            ExpressionKind::Number(_)
            | ExpressionKind::Error
            | ExpressionKind::String(_)
            | ExpressionKind::ModuleRef { .. } => {}
        }
    }

    fn warn_unused_aliases(&mut self) {
        for definition in &self.alias_definitions {
            if !definition.referenced {
                self.warnings.push(CompileWarning::UnusedAlias {
                    name: definition.name.clone(),
                    span: definition.span.clone(),
                });
            }
        }
    }
    fn register_function_names(&mut self, func: &Statement) -> ParseResult<()> {
        if let StatementKind::Function { headers, .. } = &func.node {
            // Track which script names we've already registered
            let mut registered_names: std::collections::HashSet<String> =
                std::collections::HashSet::new();

            for header in headers {
                // Only define the script name once (even if it has multiple headers)
                if !registered_names.contains(&header.name) {
                    registered_names.insert(header.name.clone());
                    self.symbols.define_global(
                        header.name.clone(),
                        SymbolType::Function,
                        func.span.clone(),
                    )?;
                }
            }
        }
        Ok(())
    }
    fn register_action_name(&mut self, stmt: &Statement) -> ParseResult<()> {
        if let StatementKind::Action { name, .. } = &stmt.node {
            self.symbols
                .define_global(name.clone(), SymbolType::Action, stmt.span.clone())?;
        }
        Ok(())
    }
    fn validate_function_body(&mut self, func: &[Statement]) -> ParseResult<()> {
        self.symbols.enter_scope();
        self.loop_depth = 0;
        self.register_labels_in_block(func)?;
        self.validate_block(func)?;
        self.symbols.exit_scope();
        Ok(())
    }

    /// Enforce the statement restrictions shared by named and inline actions.
    fn validate_action_body(&mut self, body: &[Statement]) -> ParseResult<()> {
        for stmt in body {
            match &stmt.node {
                StatementKind::ScriptCommand { args, .. } => {
                    for arg in args {
                        self.validate_expression(arg)?;
                    }
                }
                StatementKind::End | StatementKind::EndMovement => {}
                _ => {
                    return Err(analysis_error(
                        stmt.span.clone(),
                        "Actions can only contain Commands and 'End'. Logic (If/Jump) and Aliases are not allowed.",
                    ));
                }
            }
        }
        Ok(())
    }
    fn register_labels_in_block(&mut self, block: &[Statement]) -> ParseResult<()> {
        for stmt in block {
            match &stmt.node {
                StatementKind::Label(name) => {
                    if name.starts_with('.') {
                        self.symbols.define_scoped(
                            name.clone(),
                            SymbolType::Label,
                            stmt.span.clone(),
                        )?;
                    } else {
                        self.symbols.define_global(
                            name.clone(),
                            SymbolType::Label,
                            stmt.span.clone(),
                        )?;
                    }
                }
                // recursively find labels inside if and while blocks and add to script scope
                StatementKind::IfStatement {
                    body, elseblock, ..
                } => {
                    self.register_labels_in_block(body)?;
                    if let Some(else_b) = elseblock {
                        self.register_labels_in_block(else_b)?;
                    }
                }
                StatementKind::WhileStatement { body, .. } => {
                    self.register_labels_in_block(body)?;
                }
                StatementKind::MatchStatement { cases, default, .. } => {
                    for case in cases {
                        self.register_labels_in_block(&case.body)?;
                    }
                    if let Some(default_body) = default {
                        self.register_labels_in_block(default_body)?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
    fn validate_block(&mut self, block: &[Statement]) -> ParseResult<()> {
        for stmt in block {
            self.validate_statement(stmt)?;
        }
        Ok(())
    }
    /// Validate one statement and recursively validate any nested blocks.
    fn validate_statement(&mut self, stmt: &Statement) -> ParseResult<()> {
        match &stmt.node {
            StatementKind::Jump(target_expr) => {
                self.validate_jump_target(target_expr)?;
            }
            StatementKind::IfStatement {
                condition,
                body,
                elseblock,
            } => {
                self.validate_expression(condition)?;
                self.validate_block(body)?;

                if let Some(else_b) = elseblock {
                    self.validate_block(else_b)?;
                }
            }
            StatementKind::WhileStatement { condition, body } => {
                self.validate_expression(condition)?;
                self.loop_depth += 1;
                self.validate_block(body)?;
                self.loop_depth -= 1;
            }
            StatementKind::MatchStatement {
                subject,
                cases,
                default,
            } => {
                self.validate_match_subject(subject, &stmt.span)?;
                for case in cases {
                    for value in &case.values {
                        self.validate_expression(value)?;
                    }
                    self.validate_block(&case.body)?;
                }
                if let Some(default_body) = default {
                    self.validate_block(default_body)?;
                }
            }
            StatementKind::Break => {
                if self.loop_depth == 0 {
                    return Err(analysis_error(
                        stmt.span.clone(),
                        "break statement can only be used inside a while loop".to_string(),
                    ));
                }
            }
            StatementKind::ScriptCommand { command, args } => {
                self.validate_command(command, args, &stmt.span)?;
                for (index, arg) in args.iter().enumerate() {
                    if index == 0
                        && self
                            .database
                            .is_some_and(|db| db.is_global_script_call(command))
                        && matches!(arg.node, ExpressionKind::ModuleRef { .. })
                    {
                        continue;
                    }
                    if let ExpressionKind::InlineAction { body } = &arg.node {
                        self.validate_action_body(body)?;
                    } else {
                        self.validate_expression(arg)?;
                    }
                }
            }
            StatementKind::AliasStatement { .. } => {
                self.register_alias(stmt)?;
            }
            StatementKind::MenuBuilder {
                entries, config, ..
            } => {
                self.validate_menu_builder(entries, config, &stmt.span)?;
            }
            // labels already gathered, skip; error placeholders too
            StatementKind::Label(_)
            | StatementKind::Return
            | StatementKind::End
            | StatementKind::Error => {}
            _ => {
                return Err(analysis_error(
                    stmt.span.clone(),
                    format!("unexpected statement: {:?}", stmt.node),
                ));
            }
        }
        Ok(())
    }

    /// Check if a symbol exists (in symbol table OR constants db)
    fn resolve_symbol(&self, name: &str) -> Option<SymbolType> {
        // 1. Check local/global symbols
        if let Some(kind) = self.symbols.resolve(name) {
            return Some(kind.clone());
        }

        // 2. Fallback: Check constants DB
        if let Some(db) = self.constants
            && let Some(value) = db.get(name)
        {
            return Some(SymbolType::Constant(value));
        }

        // 3. Fallback: Check condition identifiers (EQUAL, LESS, etc.)
        if let Some(cond) = ComparisonOperator::parse(name) {
            return Some(SymbolType::Constant(cond as i32));
        }

        None
    }

    /// Suffix for undefined symbol errors in projects where headers define constants.
    fn missing_include_hint(&self) -> &'static str {
        if self.constants.is_some_and(ConstantDb::resolves_includes) {
            ". Did you forget to include a header?"
        } else {
            ""
        }
    }

    /// Look up a command in the database
    fn get_command(&self, name: &str) -> Option<&Command> {
        self.database?.get_command(name).ok()
    }

    fn is_command_call(&self, expr: &Expression) -> bool {
        matches!(
            &expr.node,
            ExpressionKind::Call { function, .. }
                if matches!(&function.node, ExpressionKind::Identifier(name) if self.get_command(name).is_some())
        )
    }

    /// Pick which param list this call should be checked against.
    ///
    /// This keeps analysis and lowering in sync. Returns the shape and, if any
    /// variant condition failed to evaluate, the name of the first failing condition.
    fn select_command_shape<'b>(
        &self,
        cmd: &'b Command,
        args: &[Expression],
    ) -> (ResolvedCommandShape<'b>, Option<String>) {
        let first_arg_u8 = args
            .first()
            .and_then(|arg| self.resolve_expression_to_int(arg).ok())
            .and_then(|value| u8::try_from(value).ok());

        let mut failed_condition: Option<String> = None;
        let shape = cmd.resolve_source_call_shape(first_arg_u8, |condition, params| {
            if let Ok(b) = self.evaluate_variant_condition_with_arg_count(condition, args, params) {
                b
            } else {
                if failed_condition.is_none() {
                    failed_condition = Some(condition.to_string());
                }
                false
            }
        });
        (shape, failed_condition)
    }

    /// Check if a command is autovar-compatible (has a result parameter with `VAR_RESULT` default)
    fn is_autovar_command(&self, name: &str) -> bool {
        self.get_autovar_param_index(name).is_some()
    }

    /// Get the autovar parameter index for a command (the parameter that stores the result)
    fn get_autovar_param_index(&self, name: &str) -> Option<usize> {
        let cmd = self.get_command(name)?;
        crate::autovar::autovar_param_index(cmd)
    }

    /// Checks that the call in `expr` supports autovar and has a valid destination.
    ///
    /// Returns an error if validation fails and records warnings for input arguments.
    fn validate_autovar_call(&mut self, expr: &Expression) -> ParseResult<()> {
        let ExpressionKind::Call {
            function,
            args,
            destination,
        } = &expr.node
        else {
            unreachable!("autovar validation requires a call expression");
        };
        let span = &expr.span;
        let ExpressionKind::Identifier(name) = &function.node else {
            return Err(analysis_error(
                span.clone(),
                "Autovar calls must use a command name".to_string(),
            ));
        };

        if !self.is_autovar_command(name) {
            return Err(analysis_error(
                span.clone(),
                format!(
                    "Command '{}' cannot be used as a value because it does not return a result. \
                     Only commands with a destVar/destVarID parameter that defaults to VAR_RESULT can be used this way.",
                    name
                ),
            ));
        }

        let Some(autovar_index) = self.get_autovar_param_index(name) else {
            return Err(analysis_error(
                span.clone(),
                format!(
                    "Internal error: could not find autovar parameter for '{}'",
                    name
                ),
            ));
        };

        if args.len() > autovar_index {
            return Err(analysis_error(
                span.clone(),
                format!(
                    "When using '{}' as a value, do not specify the result variable in its arguments; use .into(variable) to override it. \
                     Provide only the first {} argument(s).",
                    name, autovar_index
                ),
            ));
        }

        if let Some(variable) = destination {
            self.resolve_expression_to_int(variable)?;
            if self
                .database
                .and_then(|db| {
                    crate::autovar::autovar_call_parts(expr, db, |variable| {
                        self.resolve_expression_to_int(variable).ok()
                    })
                })
                .is_none()
            {
                return Err(analysis_error(
                    variable.span.clone(),
                    ".into() requires a variable ID from 0x4000 to 0xFFFF".to_string(),
                ));
            }
        }

        for arg in args {
            self.validate_expression(arg)?;
        }

        Ok(())
    }

    /// Validates `subject` for a match statement and returns an error if it is not supported.
    ///
    /// Uses `stmt_span` for errors that need the whole statement.
    fn validate_match_subject(
        &mut self,
        subject: &Expression,
        stmt_span: &Range<usize>,
    ) -> ParseResult<()> {
        match &subject.node {
            ExpressionKind::Identifier(name) => match self.resolve_symbol(name) {
                Some(SymbolType::Variable(_) | SymbolType::Constant(_)) => Ok(()),
                Some(_) => Err(analysis_error(
                    subject.span.clone(),
                    format!(
                        "match subject '{}' must be a variable, not a label or function",
                        name
                    ),
                )),
                None => Err(analysis_error(
                    subject.span.clone(),
                    format!(
                        "Undefined symbol '{name}' in match subject{}",
                        self.missing_include_hint()
                    ),
                )),
            },
            ExpressionKind::Number(n) => {
                if *n >= 0x4000 {
                    Ok(())
                } else {
                    Err(analysis_error(
                        subject.span.clone(),
                        format!(
                            "match subject must be a variable (>= 0x4000), got literal value {}",
                            n
                        ),
                    ))
                }
            }
            ExpressionKind::Call { .. } => self.validate_autovar_call(subject),
            _ => Err(analysis_error(
                stmt_span.clone(),
                "match subject must be a variable or an autovar command call".to_string(),
            )),
        }
    }

    /// Validate command parameters (count and types)
    fn validate_command(
        &mut self,
        command: &str,
        args: &[Expression],
        span: &Range<usize>,
    ) -> ParseResult<()> {
        let Some(cmd) = self.get_command(command) else {
            // Lowering needs a database entry for every command.
            if self.database.is_some() {
                return Err(analysis_error(
                    span.clone(),
                    format!("Unknown command '{}'", command),
                ));
            }
            return Ok(());
        };

        // Analysis checks the args against the chosen source shape. Defaults and `emit_args`
        // happen later during lowering. Clone params so the borrow through `shape` ends
        // before `self.warnings.push` below.
        let (shape, failed_condition) = self.select_command_shape(cmd, args);
        let params = shape.params.to_vec();
        let is_macro = cmd.is_macro();
        if let Some(condition) = failed_condition {
            self.warnings
                .push(CompileWarning::VariantConditionUnresolvable {
                    command: command.to_string(),
                    condition,
                    span: span.clone(),
                });
        }
        let actual_count = args.len();
        let required_count = params
            .iter()
            .filter(|p| !p.optional && p.default.is_none())
            .count();
        let max_count = params.len();

        if actual_count < required_count {
            return Err(analysis_error(
                span.clone(),
                format!(
                    "Command '{}' requires at least {} argument(s), got {}",
                    command, required_count, actual_count
                ),
            ));
        }

        if actual_count > max_count {
            return Err(analysis_error(
                span.clone(),
                format!(
                    "Command '{}' accepts at most {} argument(s), got {}",
                    command, max_count, actual_count
                ),
            ));
        }

        // Skip type validation for macros since their param types are hints,
        // not actual requirements (the expanded commands determine the real types)
        if !is_macro {
            for (i, (arg, param)) in args.iter().zip(params.iter()).enumerate() {
                self.validate_argument_type(arg, &param.param_type, command, &param.name, i)?;
            }
        }

        Ok(())
    }

    /// Evaluates `condition` using `args` and parameter names from `params`.
    ///
    /// Returns whether the variant matches, or an error.
    /// Autovar calls count as their chosen result variable for variant selection.
    fn evaluate_variant_condition_with_arg_count(
        &self,
        condition: &str,
        args: &[Expression],
        params: &[ParamDef],
    ) -> ParseResult<bool> {
        super::macro_condition::evaluate_macro_variant_condition(
            condition,
            args,
            params,
            |expr| {
                self.database
                    .and_then(|db| {
                        crate::autovar::autovar_call_parts(expr, db, |variable| {
                            self.resolve_expression_to_int(variable).ok()
                        })
                    })
                    .map(|(_, _, variable)| variable)
                    .or_else(|| self.resolve_expression_to_int(expr).ok())
            },
            |name| match self.resolve_symbol(name) {
                Some(SymbolType::Constant(val) | SymbolType::Variable(val)) => Some(i64::from(val)),
                _ => None,
            },
        )
        .map_err(|_| {
            analysis_error(
                0..0,
                format!("Failed to evaluate variant condition '{}'", condition),
            )
        })
    }

    /// Resolve an expression that must be a compile-time integer.
    fn resolve_expression_to_int(&self, expr: &Expression) -> ParseResult<i32> {
        match &expr.node {
            ExpressionKind::Number(n) => Ok(*n),
            ExpressionKind::Identifier(name) => match self.resolve_symbol(name) {
                Some(SymbolType::Constant(val) | SymbolType::Variable(val)) => Ok(val),
                _ => Err(analysis_error(
                    expr.span.clone(),
                    format!(
                        "Could not resolve '{}' to an integer expression{}",
                        name,
                        self.missing_include_hint()
                    ),
                )),
            },
            ExpressionKind::Prefix { operator, id } => {
                let value = self.resolve_expression_to_int(id)?;
                match operator {
                    super::token::TokenType::Minus => Ok(-value),
                    super::token::TokenType::Plus => Ok(value),
                    _ => Err(analysis_error(
                        expr.span.clone(),
                        format!(
                            "Unsupported prefix operator {:?} in integer expression",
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
                let left = self.resolve_expression_to_int(left)?;
                let right = self.resolve_expression_to_int(right)?;
                match operator {
                    super::token::TokenType::Plus => left.checked_add(right),
                    super::token::TokenType::Minus => left.checked_sub(right),
                    super::token::TokenType::Mul => left.checked_mul(right),
                    _ => None,
                }
                .ok_or_else(|| {
                    analysis_error(
                        expr.span.clone(),
                        format!(
                            "Unsupported or overflowing operator {:?} in integer expression",
                            operator
                        ),
                    )
                })
            }
            ExpressionKind::Call { function, .. } => {
                let ExpressionKind::Identifier(name) = &function.node else {
                    return Err(analysis_error(
                        expr.span.clone(),
                        "Call-like constant expressions must use a simple name".to_string(),
                    ));
                };

                if self.get_command(name).is_some() {
                    return Err(analysis_error(
                        expr.span.clone(),
                        format!("Command '{}' cannot be used as a constant expression", name),
                    ));
                }

                let expr_text = expr
                    .to_constant_eval_source()
                    .map_err(|message| analysis_error(expr.span.clone(), message))?;
                if let Some(constants) = self.constants
                    && let Some(value) = constants.evaluate_expression(&expr_text)
                {
                    return Ok(value);
                }

                Err(analysis_error(
                    expr.span.clone(),
                    format!("Could not resolve '{}' as a constant expression", expr_text),
                ))
            }
            ExpressionKind::Label(_)
            | ExpressionKind::InlineAction { .. }
            | ExpressionKind::ModuleRef { .. }
            | ExpressionKind::Error
            | ExpressionKind::String(_) => Err(analysis_error(
                expr.span.clone(),
                format!(
                    "Unsupported expression {:?} in integer expression",
                    expr.node
                ),
            )),
        }
    }

    /// Validate that an argument matches the expected parameter type
    fn validate_argument_type(
        &self,
        arg: &Expression,
        param_type: &ParamType,
        command: &str,
        param_name: &str,
        arg_index: usize,
    ) -> ParseResult<()> {
        match &arg.node {
            ExpressionKind::Number(n) => {
                Self::validate_number_for_type(
                    *n, param_type, &arg.span, command, param_name, arg_index,
                )?;
            }
            ExpressionKind::Label(_)
                if !matches!(
                    param_type,
                    ParamType::Label | ParamType::ScriptId | ParamType::MovementId
                ) =>
            {
                return Err(analysis_error(
                    arg.span.clone(),
                    format!(
                        "Argument {} ('{}') for '{}' expects {:?}, got a label reference",
                        arg_index + 1,
                        param_name,
                        command,
                        param_type
                    ),
                ));
            }
            ExpressionKind::InlineAction { .. } => {
                let accepts_inline_action = arg_index == 1
                    && self.database.is_some_and(|db| {
                        let Ok(command) = db.get_command(command) else {
                            return false;
                        };
                        db.get_command("ApplyMovement")
                            .is_ok_and(|apply_movement| std::ptr::eq(command, apply_movement))
                    });
                if !accepts_inline_action {
                    return Err(analysis_error(
                        arg.span.clone(),
                        format!(
                            "Argument {} ('{}') for '{}' does not accept an inline action",
                            arg_index + 1,
                            param_name,
                            command
                        ),
                    ));
                }
            }
            ExpressionKind::Identifier(name) => {
                if let Some(SymbolType::Constant(value)) = self.resolve_symbol(name) {
                    Self::validate_number_for_type(
                        value, param_type, &arg.span, command, param_name, arg_index,
                    )?;
                }
            }
            _ => {}
        }

        Ok(())
    }

    /// Validate that a number fits within the range for a parameter type
    fn validate_number_for_type(
        n: i32,
        param_type: &ParamType,
        span: &Range<usize>,
        command: &str,
        param_name: &str,
        arg_index: usize,
    ) -> ParseResult<()> {
        let (valid, type_desc) = match param_type {
            ParamType::U8 => {
                let fits_unsigned = u8::try_from(n).is_ok();
                let fits_signed = i8::try_from(n).is_ok();
                (fits_unsigned || fits_signed, "u8 (0-255)")
            }
            ParamType::U16 | ParamType::Var | ParamType::Flag | ParamType::MsgId => {
                let fits_unsigned = u16::try_from(n).is_ok();
                let fits_signed = i16::try_from(n).is_ok();
                (fits_unsigned || fits_signed, "u16 (0-65535)")
            }
            ParamType::U32 | ParamType::Label | ParamType::ScriptId | ParamType::MovementId => {
                (n >= 0, "u32 (non-negative)")
            }
            ParamType::Unknown => (true, "unknown"),
        };

        if !valid {
            return Err(analysis_error(
                span.clone(),
                format!(
                    "Argument {} ('{}') for '{}' is out of range: {} does not fit in {}",
                    arg_index + 1,
                    param_name,
                    command,
                    n,
                    type_desc
                ),
            ));
        }

        Ok(())
    }

    /// Checks `expr` outside command-specific argument handling.
    ///
    /// Returns an error if the expression is invalid and records any warnings.
    pub fn validate_expression(&mut self, expr: &Expression) -> ParseResult<()> {
        match &expr.node {
            ExpressionKind::Number(_) | ExpressionKind::Label(_) | ExpressionKind::Error => {}
            ExpressionKind::ModuleRef { .. } => {
                return Err(analysis_error(
                    expr.span.clone(),
                    "Cross-file script references are only valid as the first argument to a global script call"
                        .to_string(),
                ));
            }
            ExpressionKind::Identifier(name) => {
                if self.resolve_symbol(name).is_none() {
                    return Err(analysis_error(
                        expr.span.clone(),
                        format!("Undefined symbol: '{name}'{}", self.missing_include_hint()),
                    ));
                }
            }
            ExpressionKind::Infix { left, right, .. } => {
                self.validate_expression(left)?;
                self.validate_expression(right)?;
            }
            ExpressionKind::Prefix { id, .. } => {
                self.validate_expression(id)?;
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
                    unreachable!()
                };
                for (i, (seg, seg_start)) in segs.iter().enumerate() {
                    let line = seg.trim_end_matches([' ', '\t', '\r']);
                    if uxie::format_line_is_too_long(line).unwrap_or(false) {
                        self.warnings.push(CompileWarning::MessageLineTooLong {
                            span: *seg_start..*seg_start + line.len(),
                            line_index: i + 1,
                        });
                    }
                }
                let text = format_string_segments(segs);
                let encoding_errors = uxie::validate_message(&text);
                if !encoding_errors.is_empty() {
                    return Err(analysis_error(
                        args[0].span.clone(),
                        format!(
                            "Encoding error in format() string:\n{}",
                            encoding_errors[0].span_marker()
                        ),
                    ));
                }
            }
            ExpressionKind::Call { destination, .. } => {
                if destination.is_some() || self.is_command_call(expr) {
                    self.validate_autovar_call(expr)?;
                } else {
                    self.resolve_expression_to_int(expr).map(|_| ())?;
                }
            }
            ExpressionKind::InlineAction { .. } => {
                return Err(analysis_error(
                    expr.span.clone(),
                    "Inline actions are only valid as command arguments",
                ));
            }
            ExpressionKind::String(segs) => {
                for (i, (seg, seg_start)) in segs.iter().enumerate() {
                    // A measurement failure means the segment is malformed; the
                    // encoding check below reports that properly, so just skip
                    // the width warning here.
                    if uxie::format_line_is_too_long(seg).unwrap_or(false) {
                        self.warnings
                            .push(super::diagnostic::CompileWarning::MessageLineTooLong {
                                span: *seg_start..*seg_start + seg.len(),
                                line_index: i + 1,
                            });
                    }
                }
                let flat = segs
                    .iter()
                    .map(|(s, _)| s.as_str())
                    .collect::<Vec<_>>()
                    .join(" ");
                let encoding_errors = uxie::validate_message(&flat);
                if !encoding_errors.is_empty() {
                    return Err(analysis_error(
                        expr.span.clone(),
                        format!(
                            "Encoding error in string:\n{}",
                            encoding_errors[0].span_marker()
                        ),
                    ));
                }
            }
        }
        Ok(())
    }

    /// Ensure a jump expression names an addressable code target.
    fn validate_jump_target(&self, expr: &Expression) -> ParseResult<()> {
        let (ExpressionKind::Label(name) | ExpressionKind::Identifier(name)) = &expr.node else {
            return Ok(());
        };

        match self.resolve_symbol(name) {
            Some(SymbolType::Function | SymbolType::Action | SymbolType::Label) => Ok(()),
            Some(_) => Err(analysis_error(
                expr.span.clone(),
                format!("Jump target '{}' is not a label, function, or action", name),
            )),
            None => Err(analysis_error(
                expr.span.clone(),
                format!(
                    "Jump target '{}' not found. (Did you forget to define the label?)",
                    name
                ),
            )),
        }
    }

    /// Validate menu entry limits, game-specific methods, and jump targets.
    #[allow(clippy::too_many_lines)]
    fn validate_menu_builder(
        &mut self,
        entries: &[MenuEntry],
        config: &MenuConfig,
        span: &Range<usize>,
    ) -> ParseResult<()> {
        if entries.is_empty() {
            return Err(analysis_error(
                span.clone(),
                "Menu builder requires at least one entry".to_string(),
            ));
        }
        if entries.len() > 28 {
            return Err(analysis_error(
                span.clone(),
                "Menu builder supports at most 28 entries".to_string(),
            ));
        }
        for entry in entries {
            self.validate_expression(&entry.label)?;
            if let Some(hover) = &entry.hover {
                self.validate_expression(hover)?;
            }
            // The target must be a simple label/identifier, not an expression.
            if !matches!(
                &entry.target.node,
                ExpressionKind::Label(_) | ExpressionKind::Identifier(_)
            ) {
                return Err(analysis_error(
                    entry.target.span.clone(),
                    "menu entry target must be a label".to_string(),
                ));
            }
            self.validate_jump_target(&entry.target)?;
        }
        if let Some((x, y)) = &config.position {
            self.validate_expression(x)?;
            self.validate_expression(y)?;
            for coordinate in [x, y] {
                let value = self.resolve_expression_to_int(coordinate)?;
                if u8::try_from(value).is_err() {
                    return Err(analysis_error(
                        coordinate.span.clone(),
                        ".position() coordinates must fit in an unsigned byte".to_string(),
                    ));
                }
            }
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
            self.validate_expression(expr)?;
        }
        if let Some(cursor) = &config.cursor {
            let cursor_value = self.resolve_expression_to_int(cursor)?;
            if cursor_value < 0
                || usize::try_from(cursor_value).map_or(true, |value| value >= entries.len())
            {
                return Err(analysis_error(
                    cursor.span.clone(),
                    format!(
                        ".cursor() must select one of the {} menu entries",
                        entries.len()
                    ),
                ));
            }
        }
        if let Some(width) = &config.width
            && self.resolve_expression_to_int(width)? <= 0
        {
            return Err(analysis_error(
                width.span.clone(),
                ".width() must be greater than zero".to_string(),
            ));
        }
        let columns_count = if let Some(columns) = &config.columns {
            let value = self.resolve_expression_to_int(columns)?;
            if value <= 0 {
                return Err(analysis_error(
                    columns.span.clone(),
                    ".columns() must be greater than zero".to_string(),
                ));
            }
            usize::try_from(value).expect("positive i32 fits usize")
        } else {
            1
        };

        if let Some(family) = self.database.and_then(DatabaseV2::game_family) {
            let is_dp_or_pt = matches!(family, GameFamily::DP | GameFamily::Platinum);
            let list_required =
                entries.iter().any(|entry| entry.hover.is_some()) || config.width.is_some();
            let is_list = is_dp_or_pt && (list_required || config.scrollable == Some(true));

            if is_dp_or_pt && list_required && config.scrollable == Some(false) {
                self.warnings
                    .push(CompileWarning::MenuScrollableFalseOverridden { span: span.clone() });
            }

            if config.columns.is_some() && is_list {
                return Err(analysis_error(
                    span.clone(),
                    ".columns() is only valid for normal (non-list) menus".to_string(),
                ));
            }
            if config.width.is_some() && family != GameFamily::Platinum {
                return Err(analysis_error(
                    span.clone(),
                    ".width() is only supported on Platinum menus".to_string(),
                ));
            }
            if config.anchor.is_some() && family != GameFamily::Platinum {
                return Err(analysis_error(
                    span.clone(),
                    ".anchor() is only supported on Platinum menus".to_string(),
                ));
            }
            if config.anchor == Some(true) && (config.width.is_some() || config.columns.is_some()) {
                return Err(analysis_error(
                    span.clone(),
                    ".anchor(right) cannot be combined with .width() or .columns()".to_string(),
                ));
            }
            if config.scrollable.is_some() && family == GameFamily::HGSS {
                return Err(analysis_error(
                    span.clone(),
                    ".scrollable() is not supported on HGSS menus".to_string(),
                ));
            }
            if config.columns.is_some() && family == GameFamily::HGSS {
                return Err(analysis_error(
                    span.clone(),
                    ".columns() is not supported on HGSS menus".to_string(),
                ));
            }
            if is_dp_or_pt && !is_list {
                if let Some(columns) = &config.columns
                    && !entries.len().is_multiple_of(columns_count)
                {
                    return Err(analysis_error(
                        columns.span.clone(),
                        format!(
                            "{} menu entries cannot be divided evenly into {columns_count} columns",
                            entries.len()
                        ),
                    ));
                }
                let rows = entries.len().div_ceil(columns_count);
                let has_prompt = config.prompt.is_some();
                let max_rows = if has_prompt { 8 } else { 11 };
                if rows > max_rows {
                    self.warnings.push(CompileWarning::NormalMenuTooTall {
                        rows,
                        max_rows,
                        has_prompt,
                        span: span.clone(),
                    });
                }
            }
        }
        if let Some(cancel) = &config.cancel {
            if !matches!(
                &cancel.node,
                ExpressionKind::Label(_) | ExpressionKind::Identifier(_)
            ) {
                return Err(analysis_error(
                    cancel.span.clone(),
                    ".cancel expects a label".to_string(),
                ));
            }
            self.validate_jump_target(cancel)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler::ast::{ExpressionKind, ScriptHeader, StatementKind};
    use crate::database::{CommandType, DatabaseMeta, Variant};
    use std::collections::HashMap;

    /// Checks that wide source lines are underlined in plain and formatted strings.
    #[test]
    fn message_line_warnings_keep_source_positions() {
        let db = DatabaseV2::test_platinum();
        let constants = ConstantDb::new();
        let long_line = "hello ".repeat(20).trim_end().to_string();
        for formatted in [false, true] {
            let literal = format!("\"\n    Pokémon\n    {long_line}\n    End\n\"");
            let argument = if formatted {
                format!("format({literal})")
            } else {
                literal
            };
            let source = format!("script Test #1:\n    MessageFromBank 1, {argument}\n    End\n");
            let ast = crate::compiler::Parser::new(crate::compiler::Lexer::new(&source))
                .parse_script_file()
                .unwrap();
            let mut analyzer = Analyzer::with_database(&constants, db);
            analyzer.analyze(&ast).unwrap();
            let start = source.find(&long_line).unwrap();
            assert!(
                matches!(
                    analyzer.warnings.as_slice(),
                    [CompileWarning::MessageLineTooLong { span, line_index: 3 }]
                        if *span == (start..start + long_line.len())
                ),
                "{:?}",
                analyzer.warnings,
            );
            assert!(
                analyzer.warnings[0]
                    .message()
                    .contains("format() inserts extra breaks as needed")
            );
        }
    }

    fn view_rankings_shape_db() -> DatabaseV2 {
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

    #[test]
    fn test_analyzer_registers_alias() {
        let mut analyzer = Analyzer::new();
        let alias_stmt = Statement {
            node: StatementKind::AliasStatement {
                value: Expression {
                    node: ExpressionKind::Number(1),
                    span: 0..1,
                },
                name: "global_var".to_string(),
            },
            span: 0..10,
        };
        analyzer
            .register_alias(&alias_stmt)
            .expect("Failed to register alias");
        match analyzer.symbols.resolve("global_var") {
            Some(SymbolType::Variable(id)) => assert_eq!(*id, 1),
            _ => panic!("Alias not found in symbol table"),
        }
    }

    #[test]
    fn test_analyzer_registers_alias_from_prior_alias() {
        let source = r"
alias 1 as foo
alias foo as bar

script Test #1:
    End
";
        let lexer = crate::compiler::Lexer::new(source);
        let mut parser = crate::compiler::Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let mut analyzer = Analyzer::new();
        analyzer
            .analyze(&script_file)
            .expect("Failed to analyze chained aliases");

        match analyzer.symbols.resolve("bar") {
            Some(SymbolType::Variable(id)) => assert_eq!(*id, 1),
            _ => panic!("Chained alias not found in symbol table"),
        }
    }

    #[test]
    fn test_module_ref_is_allowed_for_global_script_call() {
        let source = "script Test #1:\n    CallCommonScript scripts_common::NewGame\n    End\n";
        let mut parser = crate::compiler::Parser::new(crate::compiler::Lexer::new(source));
        let script_file = parser.parse_script_file().unwrap();
        let constants = ConstantDb::new();
        let mut analyzer = Analyzer::with_database(&constants, DatabaseV2::test_platinum());

        analyzer.analyze(&script_file).unwrap();
    }

    #[test]
    fn test_module_ref_is_allowed_for_async_global_script_alias() {
        let source = "script Test #1:\n    ParallelCommonScript scripts_common::NewGame\n    End\n";
        let mut parser = crate::compiler::Parser::new(crate::compiler::Lexer::new(source));
        let script_file = parser.parse_script_file().unwrap();
        let constants = ConstantDb::new();
        let mut analyzer = Analyzer::with_database(&constants, DatabaseV2::test_hgss());

        analyzer.analyze(&script_file).unwrap();
    }

    #[test]
    fn test_module_ref_is_rejected_for_other_commands() {
        let source = "script Test #1:\n    Message scripts_common::NewGame\n    End\n";
        let mut parser = crate::compiler::Parser::new(crate::compiler::Lexer::new(source));
        let script_file = parser.parse_script_file().unwrap();
        let constants = ConstantDb::new();
        let mut analyzer = Analyzer::with_database(&constants, DatabaseV2::test_platinum());

        let error = analyzer.analyze(&script_file).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("only valid as the first argument to a global script call")
        );
    }

    #[test]
    fn test_module_ref_is_rejected_inside_other_expressions() {
        let sources = [
            "script Test #1:\n    Message (scripts_common::NewGame + 1)\n    End\n",
            "script Test #1:\n    if scripts_common::NewGame == 1 then\n        End\n    endif\n",
            "script Test #1:\n    match 0x4000 with\n    case scripts_common::NewGame:\n        End\n    endmatch\n",
        ];
        let constants = ConstantDb::new();

        for source in sources {
            let mut parser = crate::compiler::Parser::new(crate::compiler::Lexer::new(source));
            let script_file = parser.parse_script_file().unwrap();
            let mut analyzer = Analyzer::with_database(&constants, DatabaseV2::test_platinum());

            let error = analyzer.analyze(&script_file).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("only valid as the first argument to a global script call"),
                "{error}"
            );
        }
    }

    #[test]
    fn test_module_ref_is_rejected_as_macro_argument() {
        let mut db = view_rankings_shape_db();
        db.commands.insert(
            "Forward".to_string(),
            Command {
                cmd_type: CommandType::Macro,
                id: None,
                legacy_name: None,
                description: None,
                params: vec![ParamDef {
                    name: "value".to_string(),
                    param_type: ParamType::U16,
                    const_value: None,
                    default: None,
                    optional: false,
                }],
                variants: None,
                expansion: Some(vec!["Message $value".to_string()]),
            },
        );
        let source = "script Test #1:\n    Forward scripts_common::NewGame\n    End\n";
        let mut parser = crate::compiler::Parser::new(crate::compiler::Lexer::new(source));
        let script_file = parser.parse_script_file().unwrap();
        let constants = ConstantDb::new();
        let mut analyzer = Analyzer::with_database(&constants, &db);

        let error = analyzer.analyze(&script_file).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("only valid as the first argument to a global script call")
        );
    }

    #[test]
    fn test_menu_builder_rejects_non_label_target() {
        let source = r"
alias 3 as NotALabel

script Test #1:
    Menu(
        10 -> NotALabel,
    )
    End
";
        let lexer = crate::compiler::Lexer::new(source);
        let mut parser = crate::compiler::Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let mut analyzer = Analyzer::new();
        let error = analyzer.analyze(&script_file).unwrap_err();
        assert!(error.to_string().contains("is not a label"));
    }

    #[test]
    fn test_menu_builder_rejects_invalid_configuration() {
        let db = DatabaseV2::test_platinum();
        let constants = ConstantDb::new();
        for (methods, expected) in [
            (".columns(0)", "greater than zero"),
            (".cursor(1)", "must select one of the 1 menu entries"),
            (
                ".anchor(right).width(8)",
                "cannot be combined with .width()",
            ),
        ] {
            let source = format!(
                "script Test #1:\n    Menu(10 -> Target){methods}\n    End\n\nTarget:\n    End\n"
            );
            let mut parser = crate::compiler::Parser::new(crate::compiler::Lexer::new(&source));
            let script_file = parser.parse_script_file().unwrap();
            let mut analyzer = Analyzer::with_database(&constants, db);
            let error = analyzer.analyze(&script_file).unwrap_err();

            assert!(error.to_string().contains(expected), "{error}");
        }
    }

    #[test]
    fn test_menu_builder_warns_when_scrollable_false_is_overridden() {
        for menu in [
            "Menu((10, 11) -> Target).scrollable(false)",
            "Menu(10 -> Target).scrollable(false).width(8)",
        ] {
            let source = format!(
                r"
script Test #1:
    {menu}
    End

Target:
    End
"
            );
            let mut parser = crate::compiler::Parser::new(crate::compiler::Lexer::new(&source));
            let script_file = parser.parse_script_file().unwrap();
            let constants = ConstantDb::new();
            let mut analyzer = Analyzer::with_database(&constants, DatabaseV2::test_platinum());
            analyzer.analyze(&script_file).unwrap();

            assert!(matches!(
                analyzer.warnings.as_slice(),
                [CompileWarning::MenuScrollableFalseOverridden { .. }]
            ));
        }
    }

    #[test]
    fn test_menu_builder_warns_when_normal_menu_is_too_tall() {
        for (entry_count, methods, should_warn) in [
            (8, ".prompt(1)", false),
            (9, ".prompt(1)", true),
            (11, "", false),
            (12, "", true),
            (16, ".columns(2).prompt(1)", false),
            (18, ".columns(2).prompt(1)", true),
            (12, ".scrollable()", false),
        ] {
            let entries = (0..entry_count)
                .map(|index| format!("        {index} -> Target"))
                .collect::<Vec<_>>()
                .join(",\n");
            let source = format!(
                "script Test #1:\n    Menu(\n{entries},\n    ){methods}\n    End\n\nTarget:\n    End\n"
            );
            let mut parser = crate::compiler::Parser::new(crate::compiler::Lexer::new(&source));
            let script_file = parser.parse_script_file().unwrap();
            let constants = ConstantDb::new();
            let mut analyzer = Analyzer::with_database(&constants, DatabaseV2::test_platinum());
            analyzer.analyze(&script_file).unwrap();
            let warned = analyzer
                .warnings
                .iter()
                .any(|warning| matches!(warning, CompileWarning::NormalMenuTooTall { .. }));

            assert_eq!(warned, should_warn, "{entry_count} entries with {methods}");
        }
    }

    #[test]
    fn test_menu_builder_requires_complete_multi_column_grid() {
        let constants = ConstantDb::new();
        let db = DatabaseV2::test_platinum();
        for (entry_count, cancel, should_error) in [
            (3, "", true),
            (4, ".cancel(Target)", false),
            (3, ".cancel(99 -> Target)", false),
            (4, ".cancel(99 -> Target)", true),
        ] {
            let entries = (0..entry_count)
                .map(|index| format!("        {index} -> Target"))
                .collect::<Vec<_>>()
                .join(",\n");
            let source = format!(
                "script Test #1:\n    Menu(\n{entries},\n    ).columns(2){cancel}\n    End\n\nTarget:\n    End\n"
            );
            let mut parser = crate::compiler::Parser::new(crate::compiler::Lexer::new(&source));
            let script_file = parser.parse_script_file().unwrap();
            let mut analyzer = Analyzer::with_database(&constants, db);
            let result = analyzer.analyze(&script_file);

            if should_error {
                let error = result.unwrap_err();
                assert!(
                    error.to_string().contains("cannot be divided evenly"),
                    "{error}"
                );
            } else {
                result.unwrap();
            }
        }
    }

    #[test]
    fn test_analyzer_rejects_forward_alias_reference() {
        let source = r"
alias foo as bar
alias 1 as foo

script Test #1:
    End
";
        let lexer = crate::compiler::Lexer::new(source);
        let mut parser = crate::compiler::Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let mut analyzer = Analyzer::new();
        let result = analyzer.analyze(&script_file);
        assert!(result.is_err(), "forward alias reference should fail");
    }

    #[test]
    fn test_analyzer_warns_for_unused_alias() {
        let source = r"
alias 1 as foo

script Test #1:
    End
";
        let lexer = crate::compiler::Lexer::new(source);
        let mut parser = crate::compiler::Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let mut analyzer = Analyzer::new();
        analyzer.analyze(&script_file).unwrap();

        assert!(matches!(
            analyzer.warnings.as_slice(),
            [CompileWarning::UnusedAlias { name, .. }] if name == "foo"
        ));
    }

    #[test]
    fn test_analyzer_does_not_warn_for_used_alias() {
        let source = r"
alias 1 as foo

script Test #1:
    if foo == 1 then
    endif
    End
";
        let lexer = crate::compiler::Lexer::new(source);
        let mut parser = crate::compiler::Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let mut analyzer = Analyzer::new();
        analyzer.analyze(&script_file).unwrap();

        assert!(analyzer.warnings.is_empty());
    }

    #[test]
    fn test_analyzer_warns_for_shadowed_alias() {
        let source = r"
alias 1 as foo
alias 2 as foo

script Test #1:
    if foo == 2 then
    endif
    End
";
        let lexer = crate::compiler::Lexer::new(source);
        let mut parser = crate::compiler::Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let mut analyzer = Analyzer::new();
        analyzer.analyze(&script_file).unwrap();

        assert!(matches!(
            analyzer.warnings.as_slice(),
            [CompileWarning::ShadowedAlias { name, .. }] if name == "foo"
        ));
    }

    #[test]
    fn test_break_inside_while_is_valid() {
        let db = DatabaseV2::test_platinum();
        let constants = ConstantDb::new();
        let mut analyzer = Analyzer::with_database(&constants, db);

        let source = r"
script TestFunc #1:
    while 0x8000 != 0 do
        break
    endwhile
    End
";
        let lexer = crate::compiler::Lexer::new(source);
        let mut parser = crate::compiler::Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let result = analyzer.analyze(&script_file);
        assert!(result.is_ok(), "break inside while should be valid");
    }

    #[test]
    fn test_break_outside_while_is_error() {
        let db = DatabaseV2::test_platinum();
        let constants = ConstantDb::new();
        let mut analyzer = Analyzer::with_database(&constants, db);

        let source = r"
script TestFunc #1:
    break
    End
";
        let lexer = crate::compiler::Lexer::new(source);
        let mut parser = crate::compiler::Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let result = analyzer.analyze(&script_file);
        assert!(result.is_err(), "break outside while should be an error");
        let err = format!("{:?}", result.unwrap_err());
        assert!(err.contains("break statement can only be used inside a while loop"));
    }

    #[test]
    fn test_break_after_while_is_error() {
        let db = DatabaseV2::test_platinum();
        let constants = ConstantDb::new();
        let mut analyzer = Analyzer::with_database(&constants, db);

        let source = r"
script TestFunc #1:
    while 0x8000 != 0 do
        End
    endwhile
    break
";
        let lexer = crate::compiler::Lexer::new(source);
        let mut parser = crate::compiler::Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let result = analyzer.analyze(&script_file);
        assert!(result.is_err(), "break after while should be an error");
    }

    #[test]
    fn test_break_in_if_inside_while_is_valid() {
        let db = DatabaseV2::test_platinum();
        let constants = ConstantDb::new();
        let mut analyzer = Analyzer::with_database(&constants, db);

        let source = r"
script TestFunc #1:
    while 0x8000 != 0 do
        if 0x8000 == 5 then
            break
        endif
    endwhile
    End
";
        let lexer = crate::compiler::Lexer::new(source);
        let mut parser = crate::compiler::Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let result = analyzer.analyze(&script_file);
        assert!(result.is_ok(), "break in if inside while should be valid");
    }

    #[test]
    fn test_match_with_variable_is_valid() {
        let db = DatabaseV2::test_platinum();
        let constants = ConstantDb::new();
        let mut analyzer = Analyzer::with_database(&constants, db);

        let source = r"
script TestFunc #1:
    match 0x8000 with
        case 0:
            Message 1
        else:
            Message 2
    endmatch
    End
";
        let lexer = crate::compiler::Lexer::new(source);
        let mut parser = crate::compiler::Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let result = analyzer.analyze(&script_file);
        assert!(result.is_ok(), "match with variable should be valid");
    }

    #[test]
    fn test_match_with_literal_value_is_error() {
        let db = DatabaseV2::test_platinum();
        let constants = ConstantDb::new();
        let mut analyzer = Analyzer::with_database(&constants, db);

        let source = r"
script TestFunc #1:
    match 5 with
        case 0:
            Message 1
    endmatch
    End
";
        let lexer = crate::compiler::Lexer::new(source);
        let mut parser = crate::compiler::Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let result = analyzer.analyze(&script_file);
        assert!(
            result.is_err(),
            "match with literal value should be an error"
        );
        let err = format!("{:?}", result.unwrap_err());
        assert!(err.contains("must be a variable"));
    }

    #[test]
    fn test_autovar_call_in_condition_valid() {
        let db = DatabaseV2::test_platinum();
        let constants = ConstantDb::new();
        let mut analyzer = Analyzer::with_database(&constants, db);

        let source = r"
script TestFunc #1:
    if CheckPlayerOnBike() then
        Message 1
    endif
    End
";
        let lexer = crate::compiler::Lexer::new(source);
        let mut parser = crate::compiler::Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let result = analyzer.analyze(&script_file);
        assert!(
            result.is_ok(),
            "autovar command in condition should be valid: {:?}",
            result
        );
    }

    #[test]
    fn test_autovar_call_in_match_valid() {
        let db = DatabaseV2::test_platinum();
        let constants = ConstantDb::new();
        let mut analyzer = Analyzer::with_database(&constants, db);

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
        let lexer = crate::compiler::Lexer::new(source);
        let mut parser = crate::compiler::Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let result = analyzer.analyze(&script_file);
        assert!(
            result.is_ok(),
            "autovar command in match should be valid: {:?}",
            result
        );
    }

    #[test]
    fn test_non_autovar_call_in_condition_error() {
        let db = DatabaseV2::test_platinum();
        let constants = ConstantDb::new();
        let mut analyzer = Analyzer::with_database(&constants, db);

        let source = r"
script TestFunc #1:
    if Message() then
        End
    endif
    End
";
        let lexer = crate::compiler::Lexer::new(source);
        let mut parser = crate::compiler::Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let result = analyzer.analyze(&script_file);
        assert!(
            result.is_err(),
            "non-autovar command in condition should be an error"
        );
        let err = format!("{:?}", result.unwrap_err());
        assert!(err.contains("does not return a result"));
    }

    #[test]
    fn test_autovar_call_with_comparison() {
        let db = DatabaseV2::test_platinum();
        let constants = ConstantDb::new();
        let mut analyzer = Analyzer::with_database(&constants, db);

        let source = r"
script TestFunc #1:
    if ShowYesNoMenu() == 1 then
        Message 1
    endif
    End
";
        let lexer = crate::compiler::Lexer::new(source);
        let mut parser = crate::compiler::Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let result = analyzer.analyze(&script_file);
        assert!(
            result.is_ok(),
            "autovar command with comparison should be valid: {:?}",
            result
        );
    }

    #[test]
    fn test_analyzer_detects_undefined_symbol() {
        let mut analyzer = Analyzer::new();
        let expr = Expression {
            node: ExpressionKind::Identifier("undefined_var".to_string()),
            span: 0..15,
        };
        let result = analyzer.validate_expression(&expr);
        assert!(result.is_err());
    }

    #[test]
    fn test_analyzer_registers_function_name() {
        let mut analyzer = Analyzer::new();
        let func_stmt = Statement {
            node: StatementKind::Function {
                headers: vec![ScriptHeader {
                    name: "my_function".to_string(),
                    slots: Vec::new(),
                }],
                body: vec![],
            },
            span: 0..20,
        };
        analyzer
            .register_function_names(&func_stmt)
            .expect("Failed to register script name");
        match analyzer.symbols.resolve("my_function") {
            Some(SymbolType::Function) => {}
            _ => panic!("Function name not found in symbol table"),
        }
    }

    #[test]
    fn test_analyzer_registers_labels_in_block() {
        let mut analyzer = Analyzer::new();
        let block = vec![
            Statement {
                node: StatementKind::Label("global_label".to_string()),
                span: 0..15,
            },
            Statement {
                node: StatementKind::Label(".local_label".to_string()),
                span: 16..30,
            },
        ];
        analyzer
            .register_labels_in_block(&block)
            .expect("Failed to register labels in block");
        match analyzer.symbols.resolve("global_label") {
            Some(SymbolType::Label) => {}
            _ => panic!("Global label not found in symbol table"),
        }
        match analyzer.symbols.resolve(".local_label") {
            Some(SymbolType::Label) => {}
            _ => panic!("Local label not found in symbol table"),
        }
    }

    #[test]
    fn test_analyze_full_script() {
        use crate::compiler::lexer::Lexer;
        use crate::compiler::parser::Parser;

        let source = r"
alias 0x800C as VAR_RESULT

script MainFunc #1:
    SetVar VAR_RESULT, 5
    if VAR_RESULT == 5 then
        Message 1
    endif
    Jump .done
.done:
    End

action TestMovement:
    WalkNormalNorth 3
    EndMovement
";
        let lexer = Lexer::new(source);
        let mut parser = Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let mut analyzer = Analyzer::new();
        let result = analyzer.analyze(&script_file);
        assert!(
            result.is_ok(),
            "Full script analysis should succeed: {:?}",
            result
        );

        // Check that symbols were registered
        assert!(analyzer.symbols.resolve("VAR_RESULT").is_some());
        assert!(analyzer.symbols.resolve("MainFunc").is_some());
        assert!(analyzer.symbols.resolve("TestMovement").is_some());
    }

    #[test]
    fn test_duplicate_alias_rebinds_latest_value() {
        use crate::compiler::lexer::Lexer;
        use crate::compiler::parser::Parser;

        let source = r"
alias 0x8000 as VAR_X
alias 0x8001 as VAR_X

script Dummy #1:
    End
";
        let lexer = Lexer::new(source);
        let mut parser = Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let mut analyzer = Analyzer::new();
        analyzer
            .analyze(&script_file)
            .expect("duplicate alias should rebind to the latest value");
        match analyzer.symbols.resolve("VAR_X") {
            Some(SymbolType::Variable(id)) => assert_eq!(*id, 0x8001),
            _ => panic!("Expected rebound alias in symbol table"),
        }
    }

    #[test]
    fn test_control_flow_in_action_error() {
        use crate::compiler::lexer::Lexer;
        use crate::compiler::parser::Parser;

        let source = r"
script Dummy #1:
    End

action BadAction:
    if 0x8000 == 1 then
        WalkNorth
    endif
    EndMovement
";
        let lexer = Lexer::new(source);
        let mut parser = Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let mut analyzer = Analyzer::new();
        let result = analyzer.analyze(&script_file);
        assert!(result.is_err(), "Control flow in action should cause error");
    }

    #[test]
    fn test_analyzer_stacked_headers_no_duplicate_error() {
        use crate::compiler::lexer::Lexer;
        use crate::compiler::parser::Parser;
        use crate::database::DatabaseV2;

        let source = r"
script TestFunc #1:
script TestFunc #2:
    End
";
        let db = DatabaseV2::test_platinum();
        let mut constants = ConstantDb::new();
        constants.load_from_db(db);

        let lexer = Lexer::new(source);
        let mut parser = Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let mut analyzer = Analyzer::with_constants(&constants);
        let result = analyzer.analyze(&script_file);
        assert!(
            result.is_ok(),
            "Analyzer failed to handle stacked headers: {:?}",
            result.err()
        );
    }

    #[test]
    fn test_command_parameter_count_too_few() {
        use crate::compiler::lexer::Lexer;
        use crate::compiler::parser::Parser;
        use crate::database::DatabaseV2;

        let source = r"
script Test #1:
    LockAll
    End
";
        let db = DatabaseV2::test_platinum();
        let mut constants = ConstantDb::new();
        constants.load_from_db(db);

        let lexer = Lexer::new(source);
        let mut parser = Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let mut analyzer = Analyzer::with_database(&constants, db);
        let result = analyzer.analyze(&script_file);
        assert!(
            result.is_ok(),
            "LockAll takes 0 params, should pass: {:?}",
            result.err()
        );
    }

    #[test]
    fn test_command_parameter_count_validation() {
        use crate::compiler::lexer::Lexer;
        use crate::compiler::parser::Parser;
        use crate::database::DatabaseV2;

        let source = r"
script Test #1:
    SetFlag 100
    End
";
        let db = DatabaseV2::test_platinum();
        let mut constants = ConstantDb::new();
        constants.load_from_db(db);

        let lexer = Lexer::new(source);
        let mut parser = Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let mut analyzer = Analyzer::with_database(&constants, db);
        let result = analyzer.analyze(&script_file);
        assert!(
            result.is_ok(),
            "SetFlag with 1 param should pass: {:?}",
            result.err()
        );
    }

    #[test]
    fn test_command_parameter_u8_range_overflow() {
        use crate::compiler::lexer::Lexer;
        use crate::compiler::parser::Parser;
        use crate::database::DatabaseV2;

        let source = r"
script Test #1:
    RegValueSet 999, 1
    End
";
        let db = DatabaseV2::test_platinum();
        let mut constants = ConstantDb::new();
        constants.load_from_db(db);

        let lexer = Lexer::new(source);
        let mut parser = Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let mut analyzer = Analyzer::with_database(&constants, db);
        let result = analyzer.analyze(&script_file);
        assert!(
            result.is_err(),
            "999 should overflow u8 and fail validation"
        );
        let err_msg = format!("{:?}", result.err());
        assert!(
            err_msg.contains("out of range"),
            "Error should mention out of range: {}",
            err_msg
        );
    }

    #[test]
    fn test_analyzer_without_database_skips_command_validation() {
        use crate::compiler::lexer::Lexer;
        use crate::compiler::parser::Parser;

        let source = r"
script Test #1:
    SomeUnknownCommand 1, 2, 3, 4, 5
    End
";
        let lexer = Lexer::new(source);
        let mut parser = Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let mut analyzer = Analyzer::new();
        let result = analyzer.analyze(&script_file);
        assert!(
            result.is_ok(),
            "Without database, unknown commands should be allowed: {:?}",
            result.err()
        );
    }

    #[test]
    fn test_analyzer_with_database_rejects_unknown_command() {
        use crate::compiler::lexer::Lexer;
        use crate::compiler::parser::Parser;
        use crate::database::DatabaseV2;

        let source = r"
script Test #1:
    SetFlag 100 
    oops
    End
";
        let db = DatabaseV2::test_platinum();
        let mut constants = ConstantDb::new();
        constants.load_from_db(db);

        let lexer = Lexer::new(source);
        let mut parser = Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let mut analyzer = Analyzer::with_database(&constants, db);
        let err_msg = format!("{:?}", analyzer.analyze(&script_file).err());
        assert!(
            err_msg.contains("Unknown command 'oops'"),
            "An unknown command should fail analysis: {}",
            err_msg
        );
    }

    #[test]
    fn test_command_parameter_count_too_many() {
        use crate::compiler::lexer::Lexer;
        use crate::compiler::parser::Parser;
        use crate::database::DatabaseV2;

        let source = r"
script Test #1:
    SetFlag 100, 200, 300
    End
";
        let db = DatabaseV2::test_platinum();
        let mut constants = ConstantDb::new();
        constants.load_from_db(db);

        let lexer = Lexer::new(source);
        let mut parser = Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let mut analyzer = Analyzer::with_database(&constants, db);
        let result = analyzer.analyze(&script_file);
        assert!(
            result.is_err(),
            "SetFlag with 3 args should fail (expects 1)"
        );
        let err_msg = format!("{:?}", result.err());
        assert!(
            err_msg.contains("at most 1"),
            "Error should mention max args: {}",
            err_msg
        );
    }

    #[test]
    fn test_command_missing_required_arguments() {
        use crate::compiler::lexer::Lexer;
        use crate::compiler::parser::Parser;
        use crate::database::DatabaseV2;

        let source = r"
script Test #1:
    SetFlag
    End
";
        let db = DatabaseV2::test_platinum();
        let mut constants = ConstantDb::new();
        constants.load_from_db(db);

        let lexer = Lexer::new(source);
        let mut parser = Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let mut analyzer = Analyzer::with_database(&constants, db);
        let result = analyzer.analyze(&script_file);
        assert!(
            result.is_err(),
            "SetFlag with 0 args should fail (requires 1)"
        );
        let err_msg = format!("{:?}", result.err());
        assert!(
            err_msg.contains("requires at least 1"),
            "Error should mention required args: {}",
            err_msg
        );
    }

    #[test]
    fn test_command_u16_range_valid() {
        use crate::compiler::lexer::Lexer;
        use crate::compiler::parser::Parser;
        use crate::database::DatabaseV2;

        let source = r"
script Test #1:
    SetFlag 65535
    End
";
        let db = DatabaseV2::test_platinum();
        let mut constants = ConstantDb::new();
        constants.load_from_db(db);

        let lexer = Lexer::new(source);
        let mut parser = Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let mut analyzer = Analyzer::with_database(&constants, db);
        let result = analyzer.analyze(&script_file);
        assert!(
            result.is_ok(),
            "SetFlag with 65535 should pass (max u16): {:?}",
            result.err()
        );
    }

    #[test]
    fn test_command_u16_range_overflow() {
        use crate::compiler::lexer::Lexer;
        use crate::compiler::parser::Parser;

        let source = r"
script TestFunc #1:
    SetFlag 65536
    End
";
        let db = DatabaseV2::test_platinum();
        let mut constants = ConstantDb::new();
        constants.load_from_db(db);

        let lexer = Lexer::new(source);
        let mut parser = Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let mut analyzer = Analyzer::with_database(&constants, db);
        let result = analyzer.analyze(&script_file);
        assert!(
            result.is_err(),
            "SetFlag with 65536 should fail (overflows u16)"
        );
        let err_msg = format!("{:?}", result.err());
        assert!(
            err_msg.contains("out of range"),
            "Error should mention out of range: {}",
            err_msg
        );
    }

    #[test]
    fn test_macro_param_count_validation() {
        use crate::compiler::lexer::Lexer;
        use crate::compiler::parser::Parser;

        let source = r"
script Test #1:
    GoToIfNotEnoughMoney 100000
    End
";
        let db = DatabaseV2::test_platinum();
        let constants = ConstantDb::new();

        let lexer = Lexer::new(source);
        let mut parser = Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let mut analyzer = Analyzer::with_database(&constants, db);
        let result = analyzer.analyze(&script_file);

        assert!(
            result.is_err(),
            "Macro with too few arguments should fail validation"
        );
        let err_msg = format!("{:?}", result.err().unwrap());
        assert!(
            err_msg.contains("requires") || err_msg.contains("argument"),
            "Error should mention missing arguments: {}",
            err_msg
        );
    }

    #[test]
    fn test_macro_does_not_validate_param_types() {
        use crate::compiler::lexer::Lexer;
        use crate::compiler::parser::Parser;

        // GoToIfNotEnoughMoney declares value as u16, but should accept u32 values
        // since it expands to CheckMoney which takes u32
        let source = r"
script Test #1:
    GoToIfNotEnoughMoney 100000, TestLabel
TestLabel:
    End
";
        let db = DatabaseV2::test_platinum();
        let constants = ConstantDb::new();

        let lexer = Lexer::new(source);
        let mut parser = Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let mut analyzer = Analyzer::with_database(&constants, db);
        let result = analyzer.analyze(&script_file);

        assert!(
            result.is_ok(),
            "Macro should not validate param types (value > u16::MAX is OK). Error: {:?}",
            result.err()
        );
    }

    #[test]
    fn test_command_with_default_param_can_be_omitted() {
        use crate::compiler::lexer::Lexer;
        use crate::compiler::parser::Parser;
        use crate::database::DatabaseV2;

        let source = r"
script Test #1:
    PlayCry 440
    End
";
        let db = DatabaseV2::test_platinum();
        let mut constants = ConstantDb::new();
        constants.load_from_db(db);

        let lexer = Lexer::new(source);
        let mut parser = Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let mut analyzer = Analyzer::with_database(&constants, db);
        let result = analyzer.analyze(&script_file);
        assert!(
            result.is_ok(),
            "PlayCry with 1 arg should pass (2nd param has default): {:?}",
            result.err()
        );
    }

    #[test]
    fn test_command_with_all_default_params_can_be_omitted() {
        use crate::compiler::lexer::Lexer;
        use crate::compiler::parser::Parser;
        use crate::database::DatabaseV2;

        let source = r"
script Test #1:
    PokeMartCommon
    End
";
        let db = DatabaseV2::test_platinum();
        let mut constants = ConstantDb::new();
        constants.load_from_db(db);

        let lexer = Lexer::new(source);
        let mut parser = Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let mut analyzer = Analyzer::with_database(&constants, db);
        let result = analyzer.analyze(&script_file);
        assert!(
            result.is_ok(),
            "PokeMartCommon with 0 args should pass (param has default): {:?}",
            result.err()
        );
    }

    #[test]
    fn test_command_with_variants_accepts_valid_count() {
        use crate::compiler::lexer::Lexer;
        use crate::compiler::parser::Parser;
        use crate::database::DatabaseV2;

        let source = r"
script Test #1:
    CallTVBroadcast 0, 0x800C
    End
";
        let db = DatabaseV2::test_platinum();
        let mut constants = ConstantDb::new();
        constants.load_from_db(db);

        let lexer = Lexer::new(source);
        let mut parser = Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let mut analyzer = Analyzer::with_database(&constants, db);
        let result = analyzer.analyze(&script_file);
        assert!(
            result.is_ok(),
            "CallTVBroadcast with 2 args should pass (variant 0 accepts 2): {:?}",
            result.err()
        );
    }

    #[test]
    fn test_command_variant_emit_args_accepts_source_call_shape() {
        use crate::compiler::lexer::Lexer;
        use crate::compiler::parser::Parser;

        let source = r"
script Test #1:
    ViewRankings 1, 2, 0x800C
    End
";
        let db = view_rankings_shape_db();
        let constants = ConstantDb::new();

        let lexer = Lexer::new(source);
        let mut parser = Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let mut analyzer = Analyzer::with_database(&constants, &db);
        let result = analyzer.analyze(&script_file);
        assert!(
            result.is_ok(),
            "ViewRankings 3-arg source shape should be accepted: {:?}",
            result.err()
        );
    }

    #[test]
    fn test_command_variant_emit_args_rejects_invalid_source_count() {
        use crate::compiler::lexer::Lexer;
        use crate::compiler::parser::Parser;

        let source = r"
script Test #1:
    ViewRankings 1, 2, 3, 0x800C
    End
";
        let db = view_rankings_shape_db();
        let constants = ConstantDb::new();

        let lexer = Lexer::new(source);
        let mut parser = Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let mut analyzer = Analyzer::with_database(&constants, &db);
        let result = analyzer.analyze(&script_file);
        assert!(result.is_err(), "4 args should still be rejected");
        assert!(
            format!("{:?}", result.unwrap_err()).contains("accepts at most 2 argument(s), got 4")
        );
    }

    #[test]
    fn test_command_trainer_battle_with_default() {
        use crate::compiler::lexer::Lexer;
        use crate::compiler::parser::Parser;
        use crate::database::DatabaseV2;

        let source = r"
script Test #1:
    StartTrainerBattle 913
    End
";
        let db = DatabaseV2::test_platinum();
        let mut constants = ConstantDb::new();
        constants.load_from_db(db);

        let lexer = Lexer::new(source);
        let mut parser = Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let mut analyzer = Analyzer::with_database(&constants, db);
        let result = analyzer.analyze(&script_file);
        assert!(
            result.is_ok(),
            "StartTrainerBattle with 1 arg should pass (2nd param has default): {:?}",
            result.err()
        );
    }

    #[test]
    fn test_nested_labels_in_if_are_registered() {
        use crate::compiler::lexer::Lexer;
        use crate::compiler::parser::Parser;

        let source = r"
script Test #1:
    if 0x8000 == 1 then
        Jump IfBranch
    else
        Jump ElseBranch
    endif
IfBranch:
    End
ElseBranch:
    End
";
        let lexer = Lexer::new(source);
        let mut parser = Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let mut analyzer = Analyzer::new();
        let result = analyzer.analyze(&script_file);
        assert!(
            result.is_ok(),
            "labels defined for if/else branches should be registered: {:?}",
            result.err()
        );
        assert!(analyzer.symbols.resolve("IfBranch").is_some());
        assert!(analyzer.symbols.resolve("ElseBranch").is_some());
    }

    #[test]
    fn test_nested_labels_in_while_are_registered() {
        use crate::compiler::lexer::Lexer;
        use crate::compiler::parser::Parser;

        let source = r"
script Test #1:
    while 0x8000 != 0 do
        Jump LoopExit
    endwhile
LoopExit:
    End
";
        let lexer = Lexer::new(source);
        let mut parser = Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let mut analyzer = Analyzer::new();
        let result = analyzer.analyze(&script_file);
        assert!(
            result.is_ok(),
            "labels referenced from while bodies should be registered: {:?}",
            result.err()
        );
        assert!(analyzer.symbols.resolve("LoopExit").is_some());
    }

    #[test]
    fn test_nested_labels_in_match_are_registered() {
        use crate::compiler::lexer::Lexer;
        use crate::compiler::parser::Parser;

        let source = r"
script Test #1:
    match 0x8000 with
        case 0:
            Jump CaseZero
        else:
            Jump CaseDefault
    endmatch
CaseZero:
    End
CaseDefault:
    End
";
        let lexer = Lexer::new(source);
        let mut parser = Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let mut analyzer = Analyzer::new();
        let result = analyzer.analyze(&script_file);
        assert!(
            result.is_ok(),
            "labels referenced from match branches should be registered: {:?}",
            result.err()
        );
        assert!(analyzer.symbols.resolve("CaseZero").is_some());
        assert!(analyzer.symbols.resolve("CaseDefault").is_some());
    }

    #[test]
    fn test_autovar_call_rejects_explicit_result_argument() {
        let db = DatabaseV2::test_platinum();
        let constants = ConstantDb::new();
        let mut analyzer = Analyzer::with_database(&constants, db);

        let source = r"
script TestFunc #1:
    if ShowYesNoMenu(0x800C) then
        Message 1
    endif
    End
";
        let lexer = crate::compiler::Lexer::new(source);
        let mut parser = crate::compiler::Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let result = analyzer.analyze(&script_file);
        assert!(
            result.is_err(),
            "explicit autovar destination should be rejected in conditions"
        );
        let err = format!("{:?}", result.unwrap_err());
        assert!(err.contains("do not specify the result variable"));
    }

    #[test]
    fn test_autovar_into_rejects_invalid_destinations_and_commands() {
        use crate::compiler::{Lexer, Parser};

        let db = DatabaseV2::test_platinum();
        let constants = ConstantDb::new();
        for expression in [
            "GetPlayerStarterSpecies().into(1)",
            "GetPlayerStarterSpecies().into(0x10000)",
            "GetPlayerStarterSpecies().into(MISSING_VARIABLE)",
            "GetPlayerStarterSpecies().into(GetPlayerStarterSpecies())",
            "GetPlayerStarterSpecies(0x8004).into(0x8005)",
            "PlayCry(1).into(0x8004)",
            "UnknownCommand().into(0x8004)",
            "format(\"text\").into(0x8004)",
        ] {
            let source = format!("script Test #1:\n    PlayCry {expression}\n    End\n");
            let mut parser = Parser::new(Lexer::new(&source));
            let file = parser.parse_script_file().unwrap();
            let mut analyzer = Analyzer::with_database(&constants, db);
            assert!(analyzer.analyze(&file).is_err(), "{expression}");
        }
    }

    #[test]
    fn test_autovar_into_marks_destination_alias_as_used() {
        use crate::compiler::{Lexer, Parser};

        let source = "alias 0x8004 as RESULT\nscript Test #1:\n    PlayCry GetPlayerStarterSpecies().into(RESULT)\n    End\n";
        let mut parser = Parser::new(Lexer::new(source));
        let file = parser.parse_script_file().unwrap();
        let constants = ConstantDb::new();
        let mut analyzer = Analyzer::with_database(&constants, DatabaseV2::test_platinum());
        analyzer.analyze(&file).unwrap();
        assert!(
            !analyzer
                .warnings
                .iter()
                .any(|warning| matches!(warning, CompileWarning::UnusedAlias { name, .. } if name == "RESULT"))
        );
    }

    #[test]
    fn test_match_with_named_variable_alias_is_valid() {
        use crate::compiler::lexer::Lexer;
        use crate::compiler::parser::Parser;
        use crate::database::DatabaseV2;

        let source = r"
alias 0x8000 as VAR_TEST

script Test #1:
    match VAR_TEST with
        case 0:
            End
    endmatch
";
        let db = DatabaseV2::test_platinum();
        let mut constants = ConstantDb::new();
        constants.load_from_db(db);

        let lexer = Lexer::new(source);
        let mut parser = Parser::new(lexer);
        let script_file = parser.parse_script_file().unwrap();

        let mut analyzer = Analyzer::with_database(&constants, db);
        let result = analyzer.analyze(&script_file);
        assert!(
            result.is_ok(),
            "named variable aliases should be accepted as match subjects: {:?}",
            result.err()
        );
    }

    #[test]
    fn test_validate_number_for_type_rejects_negative_u32_like_params() {
        let result =
            Analyzer::validate_number_for_type(-1, &ParamType::Label, &(0..1), "Jump", "target", 0);
        assert!(
            result.is_err(),
            "negative values must not fit u32-like params"
        );
        let err_msg = format!("{:?}", result.err());
        assert!(
            err_msg.contains("out of range"),
            "error should mention out of range: {}",
            err_msg
        );
    }
}
