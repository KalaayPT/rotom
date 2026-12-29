use std::ops::Range;

use super::{
    diagnostic::{ParseResult, analysis_error},
    token::TokenType,
};

#[derive(Debug, Clone)]
pub struct MatchCase {
    pub values: Vec<Expression>,
    pub body: Vec<Statement>,
    pub span: Range<usize>,
}

/// One entry in a `Menu(...)` builder: label text, optional selection-dependent
/// help text, and the code label to jump to when selected.
#[derive(Debug, Clone)]
pub struct MenuEntry {
    pub label: Expression,
    pub hover: Option<Expression>,
    pub target: Expression,
}

/// Configuration collected from the `.method(args)` chain of a `Menu(...)`.
///
/// Each field is `None` when the corresponding builder method was not used;
/// lowering applies the documented defaults.
#[derive(Debug, Clone, Default)]
pub struct MenuConfig {
    /// `.anchor(left|right)` — `Some(true)` = right, `Some(false)` = left.
    pub anchor: Option<bool>,
    /// `.position(x, y)` — tile coordinates.
    pub position: Option<(Expression, Expression)>,
    /// `.cursor(n)` — initial cursor position.
    pub cursor: Option<Expression>,
    /// `.prompt(text)` — message shown before the menu.
    pub prompt: Option<Expression>,
    /// `.width(n)` — list-menu window width (implies list mode).
    pub width: Option<Expression>,
    /// `.columns(n)` — normal-menu column count.
    pub columns: Option<Expression>,
    /// `.scrollable()` / `.scrollable(true)` — forces list mode on Platinum/DP.
    pub scrollable: Option<bool>,
    /// `.cancel(target)` — enables B-exit and names the fallback jump target.
    pub cancel: Option<Expression>,
}

#[derive(Debug)]
pub struct ScriptFile {
    pub aliases: Vec<Statement>,
    /// Top-level statements in source order.
    /// This includes functions, actions, and top-level aliases.
    pub items: Vec<Statement>,
    /// Number of jump table end markers (0xFD13) to emit in the binary.
    /// Defaults to 1. Set to 0 for scripts without `ScriptEntryEnd` directive.
    pub jump_table_end_marker_count: u8,
}
/// One `script Name #…:` header. A bare label has no slots.
#[derive(Debug, Clone)]
pub struct ScriptHeader {
    pub name: String,
    pub slots: Vec<SlotRange>,
}

/// The jump-table slots from `first` to `last`, or only `first`.
#[derive(Debug, Clone)]
pub struct SlotRange {
    pub first: Expression,
    pub last: Option<Expression>,
}

impl ScriptHeader {
    pub fn is_public(&self) -> bool {
        !self.slots.is_empty()
    }

    /// The expressions this header's slots are written with.
    pub fn slot_expressions(&self) -> impl Iterator<Item = &Expression> {
        self.slots
            .iter()
            .flat_map(|range| std::iter::once(&range.first).chain(&range.last))
    }

    /// List the 1-based slots of this header, using `evaluate` for the numbers
    /// and constants they are written with.
    pub fn resolve_slots(
        &self,
        evaluate: impl Fn(&Expression) -> ParseResult<i32>,
    ) -> ParseResult<Vec<u32>> {
        let resolve = |slot: &Expression| {
            let value = evaluate(slot)?;
            // Script IDs are 16-bit, so no slot can be higher.
            match u16::try_from(value) {
                Ok(id) if id > 0 => Ok(u32::from(id)),
                _ => Err(analysis_error(
                    slot.span.clone(),
                    format!(
                        "script slot IDs must be between #1 and #{}, not #{value}",
                        u16::MAX
                    ),
                )),
            }
        };

        let mut slots = Vec::new();
        for range in &self.slots {
            let first = resolve(&range.first)?;
            let Some(last_slot) = &range.last else {
                slots.push(first);
                continue;
            };
            let last = resolve(last_slot)?;
            if last < first {
                return Err(analysis_error(
                    range.first.span.start..last_slot.span.end,
                    format!(
                        "Range {first}-{last} is empty: end must be >= start. To subtract instead, use parentheses"
                    ),
                ));
            }
            slots.extend(first..=last);
        }
        Ok(slots)
    }
}

#[derive(Debug, Clone)]
pub enum StatementKind {
    Function {
        headers: Vec<ScriptHeader>,
        body: Vec<Statement>,
    },
    Action {
        name: String,
        body: Vec<Statement>,
    },
    AliasStatement {
        value: Expression,
        name: String,
    },
    Include {
        path: String,
    },
    Define {
        name: String,
        value: Expression,
    },
    IfStatement {
        condition: Box<Expression>,
        body: Vec<Statement>,
        elseblock: Option<Vec<Statement>>,
    },
    WhileStatement {
        condition: Box<Expression>,
        body: Vec<Statement>,
    },
    MatchStatement {
        subject: Box<Expression>,
        cases: Vec<MatchCase>,
        default: Option<Vec<Statement>>,
    },
    Break,
    ScriptCommand {
        command: String,
        args: Vec<Expression>,
    },
    /// A `Menu(...)` / `MenuGlobal(...)` builder with chained `.method()`
    /// configuration.
    ///
    /// `is_global` selects the global menu-entry text archive instead of the
    /// script's local archive. Each entry's `target` is a code label jumped to
    /// on selection; an explicit cancel entry is included in `entries`. When
    /// `config.cancel` is set, B-press jumps there instead.
    MenuBuilder {
        is_global: bool,
        entries: Vec<MenuEntry>,
        config: Box<MenuConfig>,
    },
    Label(String),
    Jump(Expression),
    Return,
    End,
    EndMovement,
    /// A placeholder for a statement that could not be parsed.
    ///
    /// Used by the error-tolerant parser to preserve AST structure around
    /// syntax errors.
    Error,
}

#[derive(Debug, Clone)]
pub enum ExpressionKind {
    Number(i32),
    Identifier(String),
    Prefix {
        operator: TokenType,
        id: Box<Expression>,
    },
    Infix {
        left: Box<Expression>,
        operator: TokenType,
        right: Box<Expression>,
    },
    Label(String),
    /// A cross-file script reference `module::label` (e.g.
    /// `CommonScripts::NewGame`). `module` is a canonical global-range name or
    /// a project filename-stem alias; `label` is the script entry within it.
    /// Only valid where a global script ID is expected (`CallCommonScript` et
    /// al.).
    ModuleRef {
        module: String,
        label: String,
    },
    Call {
        function: Box<Expression>,
        args: Vec<Expression>,
        /// Result variable chosen with `.into(...)`, if present.
        destination: Option<Box<Expression>>,
    },
    /// An anonymous movement block used as a command argument.
    InlineAction {
        body: Vec<Statement>,
    },
    String(Vec<(String, usize)>),
    /// A placeholder for an expression that could not be parsed.
    ///
    /// Used by the error-tolerant parser to preserve AST structure around
    /// syntax errors inside expressions.
    Error,
}
#[derive(Debug, PartialEq, Eq, PartialOrd, Copy, Clone)]
pub enum Precedence {
    Lowest,
    LogicalOr,  // ||, or
    LogicalAnd, // &&, and
    Comparison, // ==, !=, <, >, <=, >=
    Sum,        // +, -
    Product,    // *, /
    Prefix,     // !X, -X
    Call,       // Function()
}
#[derive(Debug, Clone)]
pub struct Spanned<T> {
    pub node: T,
    pub span: Range<usize>,
}

pub type Expression = Spanned<ExpressionKind>;
pub type Statement = Spanned<StatementKind>;

/// Returns the text for `format()` from parsed string segments.
///
/// Source lines become line feeds or scrolls; blank lines clear the window.
/// Explicit breaks take precedence. Empty opening and closing lines are ignored.
/// The segments and their source positions are left unchanged.
pub(crate) fn format_string_segments(segments: &[(String, usize)]) -> String {
    let mut text = String::new();
    let mut bottom_row = false;
    let mut blank_line = false;

    for (line, _) in segments {
        let line = line.trim_end_matches([' ', '\t', '\r']);
        if line.is_empty() {
            blank_line = true;
            continue;
        }

        let explicit_break = [r"\n", r"\r", r"\f"]
            .iter()
            .any(|marker| text.ends_with(marker) || line.starts_with(marker));
        if !text.is_empty() && !explicit_break {
            if blank_line {
                text.push_str(r"\r");
                bottom_row = false;
            } else if bottom_row {
                text.push_str(r"\f");
            } else {
                text.push_str(r"\n");
                bottom_row = true;
            }
        }
        blank_line = false;
        text.push_str(line);

        for pair in line.as_bytes().windows(2) {
            match pair {
                b"\\n" => bottom_row = !bottom_row,
                b"\\r" => bottom_row = false,
                _ => {}
            }
        }
    }

    text
}

impl Spanned<ExpressionKind> {
    /// Returns this expression as text for constant evaluation, or an error.
    ///
    /// Puts parentheses around each binary operation and rejects `.into(...)`.
    /// Does not change the expression.
    pub fn to_constant_eval_source(&self) -> Result<String, String> {
        self.format_source_like(true, "constant expression", "constant evaluation")
    }

    /// Returns this expression as macro argument text, or an error.
    ///
    /// Keeps `.into(...)` if present. Does not change the expression.
    pub fn to_macro_arg_source(&self) -> Result<String, String> {
        self.format_source_like(false, "macro argument", "macro argument")
    }

    /// Returns source text for this expression, or an error for an unsupported expression.
    ///
    /// If `for_constant_eval` is true, the function puts parentheses around each binary
    /// operation (for example, `(1 + 2)`) and rejects `.into(...)`.
    /// Otherwise, it writes macro argument text and keeps `.into(...)`.
    /// `domain` and `err_domain` supply the context names for error messages.
    /// Does not change the expression.
    fn format_source_like(
        &self,
        for_constant_eval: bool,
        domain: &str,
        err_domain: &str,
    ) -> Result<String, String> {
        match &self.node {
            ExpressionKind::Number(n) => Ok(n.to_string()),
            ExpressionKind::Identifier(s) | ExpressionKind::Label(s) => Ok(s.clone()),
            ExpressionKind::ModuleRef { module, label } => Ok(format!("{module}::{label}")),
            ExpressionKind::String(segs) => Ok(segs
                .iter()
                .map(|(s, _)| s.as_str())
                .collect::<Vec<_>>()
                .join(" ")),
            ExpressionKind::Prefix { operator, id } => {
                let inner = id.format_source_like(for_constant_eval, domain, err_domain)?;
                let op = match operator {
                    TokenType::Minus => "-",
                    TokenType::Plus => "+",
                    TokenType::Not => "!",
                    other => {
                        return Err(format!("Unsupported prefix operator {other:?} in {domain}"));
                    }
                };
                Ok(format!("{op}{inner}"))
            }
            ExpressionKind::Infix {
                left,
                operator,
                right,
            } => {
                let left_str = left.format_source_like(for_constant_eval, domain, err_domain)?;
                let right_str = right.format_source_like(for_constant_eval, domain, err_domain)?;
                let op = match operator {
                    TokenType::Plus => "+",
                    TokenType::Minus => "-",
                    TokenType::Mul => "*",
                    TokenType::LesserThan => "<",
                    TokenType::GreaterThan => ">",
                    TokenType::LesserEqual => "<=",
                    TokenType::GreaterEqual => ">=",
                    TokenType::Equal => "==",
                    TokenType::NotEqual => "!=",
                    TokenType::And => "&&",
                    TokenType::Or => "||",
                    other => return Err(format!("Unsupported operator {other:?} in {domain}")),
                };
                let formatted = format!("{left_str} {op} {right_str}");
                if for_constant_eval {
                    Ok(format!("({formatted})"))
                } else {
                    Ok(formatted)
                }
            }
            ExpressionKind::Call {
                function,
                args,
                destination,
            } => {
                let ExpressionKind::Identifier(name) = &function.node else {
                    return Err(format!("Call-like {err_domain} must use a simple name"));
                };

                let mut formatted_args = Vec::with_capacity(args.len());
                for arg in args {
                    formatted_args.push(arg.format_source_like(
                        for_constant_eval,
                        domain,
                        err_domain,
                    )?);
                }

                let mut call = format!("{}({})", name, formatted_args.join(", "));
                if let Some(destination) = destination {
                    if for_constant_eval {
                        return Err(
                            "Autovar calls cannot be used as constant expressions".to_string()
                        );
                    }
                    call.push_str(".into(");
                    call.push_str(&destination.to_constant_eval_source()?);
                    call.push(')');
                }
                Ok(call)
            }
            ExpressionKind::InlineAction { .. } => {
                Err(format!("Inline action cannot be used as a {err_domain}"))
            }
            ExpressionKind::Error => Err(format!("Invalid expression in {err_domain}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Checks layout conversion at source breaks and explicit markers.
    #[test]
    fn format_string_segments_preserves_layout() {
        for (source, expected) in [
            ("", ""),
            ("\n \t\n", ""),
            ("hello", "hello"),
            ("a\nb\nc\nd", r"a\nb\fc\fd"),
            ("\n\na\nb\n\nc\n\n\n", r"a\nb\rc"),
            ("a\n \t\n\nb\nc", r"a\rb\nc"),
            ("a\\n\nb\nc", r"a\nb\fc"),
            ("a\\r\nb\nc", r"a\rb\nc"),
            ("a\\n\nb\\f\nc\nd", r"a\nb\fc\fd"),
            ("a\n\\rb\nc", r"a\rb\nc"),
            ("a\\rwithin\nb\nc", r"a\rwithin\nb\fc"),
            ("a\\n\n\nb", r"a\nb"),
            ("a\\r  \nb", r"a\rb"),
            ("a\\fb\nc", r"a\fb\nc"),
            ("a\\nb\\nc\nd", r"a\nb\nc\nd"),
            ("\r\na\r\nb\r\n\r\nc\r\n", r"a\nb\rc"),
            ("Pokémon\nété\nfin", r"Pokémon\nété\ffin"),
        ] {
            let segments: Vec<_> = source
                .split('\n')
                .map(|line| (line.to_string(), 0))
                .collect();
            assert_eq!(format_string_segments(&segments), expected, "{source:?}");
        }
    }

    #[test]
    fn test_infix_constant_eval_parenthesizes_macro_arg_does_not() {
        let expr = Expression {
            node: ExpressionKind::Infix {
                left: Box::new(Expression {
                    node: ExpressionKind::Number(1),
                    span: 0..1,
                }),
                operator: TokenType::Plus,
                right: Box::new(Expression {
                    node: ExpressionKind::Number(2),
                    span: 2..3,
                }),
            },
            span: 0..3,
        };
        assert_eq!(expr.to_constant_eval_source().unwrap(), "(1 + 2)");
        assert_eq!(expr.to_macro_arg_source().unwrap(), "1 + 2");
    }

    #[test]
    fn test_prefix_formatting() {
        let expr = Expression {
            node: ExpressionKind::Prefix {
                operator: TokenType::Minus,
                id: Box::new(Expression {
                    node: ExpressionKind::Number(42),
                    span: 1..3,
                }),
            },
            span: 0..3,
        };
        assert_eq!(expr.to_constant_eval_source().unwrap(), "-42");
        assert_eq!(expr.to_macro_arg_source().unwrap(), "-42");
    }

    /// Checks that ordinary calls keep their format when no destination is specified.
    #[test]
    fn test_call_expression_formatting() {
        let expr = Expression {
            node: ExpressionKind::Call {
                function: Box::new(Expression {
                    node: ExpressionKind::Identifier("TEST".to_string()),
                    span: 0..4,
                }),
                args: vec![
                    Expression {
                        node: ExpressionKind::Number(1),
                        span: 5..6,
                    },
                    Expression {
                        node: ExpressionKind::Number(2),
                        span: 8..9,
                    },
                ],
                destination: None,
            },
            span: 0..10,
        };
        assert_eq!(expr.to_constant_eval_source().unwrap(), "TEST(1, 2)");
        assert_eq!(expr.to_macro_arg_source().unwrap(), "TEST(1, 2)");
    }

    /// Checks that calls without a command name return an error.
    #[test]
    fn test_call_non_identifier_function_contains_context() {
        let expr = Expression {
            node: ExpressionKind::Call {
                function: Box::new(Expression {
                    node: ExpressionKind::Number(42),
                    span: 0..2,
                }),
                args: vec![],
                destination: None,
            },
            span: 0..2,
        };
        let const_err = expr.to_constant_eval_source().unwrap_err();
        assert!(
            const_err.contains("constant evaluation"),
            "expected 'constant evaluation' in error, got: {const_err}"
        );
        let macro_err = expr.to_macro_arg_source().unwrap_err();
        assert!(
            macro_err.contains("macro argument"),
            "expected 'macro argument' in error, got: {macro_err}"
        );
    }

    #[test]
    fn test_string_segment_formatting() {
        let expr = Expression {
            node: ExpressionKind::String(vec![("hello".to_string(), 0), ("world".to_string(), 6)]),
            span: 0..11,
        };
        assert_eq!(expr.to_constant_eval_source().unwrap(), "hello world");
        assert_eq!(expr.to_macro_arg_source().unwrap(), "hello world");
    }

    #[test]
    fn test_error_variant_contains_contextual_message() {
        let expr = Expression {
            node: ExpressionKind::Error,
            span: 0..0,
        };
        let const_err = expr.to_constant_eval_source().unwrap_err();
        assert!(
            const_err.contains("constant evaluation"),
            "expected 'constant evaluation' in error, got: {const_err}"
        );
        let macro_err = expr.to_macro_arg_source().unwrap_err();
        assert!(
            macro_err.contains("macro argument"),
            "expected 'macro argument' in error, got: {macro_err}"
        );
    }

    #[test]
    fn test_unsupported_prefix_contains_context() {
        let expr = Expression {
            node: ExpressionKind::Prefix {
                operator: TokenType::Mul,
                id: Box::new(Expression {
                    node: ExpressionKind::Number(5),
                    span: 1..2,
                }),
            },
            span: 0..2,
        };
        let const_err = expr.to_constant_eval_source().unwrap_err();
        assert!(
            const_err.contains("constant expression"),
            "expected 'constant expression' in error, got: {const_err}"
        );
        let macro_err = expr.to_macro_arg_source().unwrap_err();
        assert!(
            macro_err.contains("macro argument"),
            "expected 'macro argument' in error, got: {macro_err}"
        );
    }

    #[test]
    fn test_unsupported_infix_contains_context() {
        let expr = Expression {
            node: ExpressionKind::Infix {
                left: Box::new(Expression {
                    node: ExpressionKind::Number(1),
                    span: 0..1,
                }),
                operator: TokenType::Assign,
                right: Box::new(Expression {
                    node: ExpressionKind::Number(2),
                    span: 2..3,
                }),
            },
            span: 0..3,
        };
        let const_err = expr.to_constant_eval_source().unwrap_err();
        assert!(
            const_err.contains("constant expression"),
            "expected 'constant expression' in error, got: {const_err}"
        );
        let macro_err = expr.to_macro_arg_source().unwrap_err();
        assert!(
            macro_err.contains("macro argument"),
            "expected 'macro argument' in error, got: {macro_err}"
        );
    }

    #[test]
    fn test_label_formats_like_identifier() {
        let expr = Expression {
            node: ExpressionKind::Label("target".to_string()),
            span: 0..6,
        };
        assert_eq!(expr.to_constant_eval_source().unwrap(), "target");
        assert_eq!(expr.to_macro_arg_source().unwrap(), "target");
    }

    #[test]
    fn test_number_formatting() {
        let expr = Expression {
            node: ExpressionKind::Number(42),
            span: 0..2,
        };
        assert_eq!(expr.to_constant_eval_source().unwrap(), "42");
        assert_eq!(expr.to_macro_arg_source().unwrap(), "42");
    }
}
