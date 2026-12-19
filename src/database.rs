//! Database module for loading V2 script command databases
//!
//! Supports the normalized V2 JSON schema from scrcmd-database.

use dashmap::DashMap;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use crate::compiler::ParseResult;
use crate::compiler::diagnostic::{CompileError, database_error};
pub use uxie::GameFamily;
use uxie::c_parser::defines::eval_expr_with_parent;
use uxie::text_bank::game_strings::TextBankIds;
use uxie::{GameLanguage, SymbolTable};

pub fn normalize_command_name(name: &str) -> String {
    name.replace('_', "").to_ascii_lowercase()
}

pub fn game_family_from_hint(hint: impl AsRef<str>) -> Option<GameFamily> {
    let hint = hint.as_ref().to_ascii_uppercase();
    if hint.contains("PLATINUM") {
        Some(GameFamily::Platinum)
    } else if hint.contains("HEARTGOLD") || hint.contains("SOULSILVER") || hint.contains("HGSS") {
        Some(GameFamily::HGSS)
    } else if hint.contains("DIAMOND") || hint.contains("PEARL") || hint.contains("DP") {
        Some(GameFamily::DP)
    } else {
        None
    }
}

pub trait GameFamilyExt {
    fn display_name(self) -> &'static str;
    fn config_name(self) -> &'static str;
}

impl GameFamilyExt for GameFamily {
    fn display_name(self) -> &'static str {
        match self {
            GameFamily::DP => "Diamond/Pearl",
            GameFamily::Platinum => "Platinum",
            GameFamily::HGSS => "HeartGold/SoulSilver",
        }
    }

    fn config_name(self) -> &'static str {
        match self {
            GameFamily::DP => "dp",
            GameFamily::Platinum => "platinum",
            GameFamily::HGSS => "hgss",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ComparisonOperator {
    Less = 0,
    Equal = 1,
    Greater = 2,
    LessEqual = 3,
    GreaterEqual = 4,
    Different = 5,
}

impl ComparisonOperator {
    pub fn from_id(id: u8) -> Option<Self> {
        match id {
            0 => Some(Self::Less),
            1 => Some(Self::Equal),
            2 => Some(Self::Greater),
            3 => Some(Self::LessEqual),
            4 => Some(Self::GreaterEqual),
            5 => Some(Self::Different),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Less => "LESS",
            Self::Equal => "EQUAL",
            Self::Greater => "GREATER",
            Self::LessEqual => "LESS_EQUAL",
            Self::GreaterEqual => "GREATER_EQUAL",
            Self::Different => "DIFFERENT",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_uppercase().as_str() {
            "LESS" => Some(Self::Less),
            "EQUAL" => Some(Self::Equal),
            "GREATER" => Some(Self::Greater),
            "LESS/EQUAL" | "LESSEQUAL" | "LESS_EQUAL" => Some(Self::LessEqual),
            "GREATER/EQUAL" | "GREATEREQUAL" | "GREATER_EQUAL" => Some(Self::GreaterEqual),
            "DIFFERENT" => Some(Self::Different),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Direction {
    Up = 0,
    Down = 1,
    Left = 2,
    Right = 3,
}

impl Direction {
    pub fn from_id(id: u8) -> Option<Self> {
        match id {
            0 => Some(Self::Up),
            1 => Some(Self::Down),
            2 => Some(Self::Left),
            3 => Some(Self::Right),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Up => "Up",
            Self::Down => "Down",
            Self::Left => "Left",
            Self::Right => "Right",
        }
    }
}

// ============================================================================
// V2 Database Schema
// ============================================================================

/// Reverse lookups into [`DatabaseV2::commands`], built lazily on first use.
///
/// Decompilation looks commands up by opcode for every instruction, and
/// compilation resolves legacy names for commands written with their DSPRE
/// spelling. A linear scan over `commands` for each of these would be quadratic.
/// The index is populated on first use and shares the lifetime of its
/// `DatabaseV2`, so reloading the database (a new instance) automatically
/// discards the stale index.
#[derive(Debug, Default)]
pub(crate) struct CommandIdIndex {
    script: HashMap<u16, String>,
    movement: HashMap<u16, String>,
    legacy: HashMap<String, String>,
}

#[derive(Debug, Deserialize)]
pub struct DatabaseV2 {
    pub meta: DatabaseMeta,
    pub commands: HashMap<String, Command>,
    #[serde(default)]
    pub sounds: HashMap<String, Sound>,
    #[serde(default)]
    pub overworld_directions: HashMap<String, String>,
    #[serde(default)]
    pub special_overworlds: HashMap<String, String>,
    #[serde(skip)]
    pub(crate) id_index: OnceLock<CommandIdIndex>,
}

#[derive(Debug, Deserialize)]
pub struct DatabaseMeta {
    pub version: String,
    #[serde(default)]
    pub generated_at: Option<String>,
    #[serde(default)]
    pub generated_from: Option<String>,
    /// Decomp repository slug (`owner/repo`) the command data was synced from.
    #[serde(default)]
    pub decomp_repo: Option<String>,
    /// Commit of [`Self::decomp_repo`] the command data was synced from.
    #[serde(default)]
    pub decomp_commit: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct Command {
    #[serde(rename = "type")]
    pub cmd_type: CommandType,
    #[serde(default)]
    pub id: Option<u16>,
    #[serde(default)]
    pub legacy_name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub params: Vec<ParamDef>,
    #[serde(default)]
    pub variants: Option<Vec<Variant>>,
    #[serde(default)]
    pub expansion: Option<Vec<String>>,
}

/// Result of [`Command::resolve_source_call_shape`].
///
/// [`Self::params`] / [`Self::emit_args`] describe the source-level argument shape.
///
/// For [`CommandType::Macro`], [`Self::macro_expansion`] is
/// the `$`-substituted template lines for the **same** variant as [`Self::params`], falling back
/// to the command-level [`Command::expansion`] when the variant does not define its own lines.
#[derive(Debug, Clone, Copy)]
pub struct ResolvedCommandShape<'a> {
    pub params: &'a [ParamDef],
    pub emit_args: Option<&'a [String]>,
    pub macro_expansion: Option<&'a Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandType {
    ScriptCmd,
    Movement,
    LevelscriptCmd,
    Macro,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ParamDef {
    pub name: String,
    #[serde(rename = "type")]
    pub param_type: ParamType,
    #[serde(rename = "const")]
    pub const_value: Option<String>,
    #[serde(default)]
    pub default: Option<String>,
    /// If true, this parameter can be omitted entirely (used for macros with arg-count variants)
    #[serde(default)]
    pub optional: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParamType {
    U8,
    U16,
    U32,
    Var,
    Flag,
    Label,
    #[serde(alias = "msg_id")]
    MsgId,
    #[serde(alias = "script_id")]
    ScriptId,
    #[serde(alias = "movement_id")]
    MovementId,
    #[serde(other)]
    Unknown,
}

impl ParamType {
    pub fn size(&self) -> usize {
        match self {
            ParamType::U8 => 1,
            ParamType::U16
            | ParamType::Var
            | ParamType::Flag
            | ParamType::MsgId
            | ParamType::Unknown => 2,
            ParamType::U32 | ParamType::Label | ParamType::ScriptId | ParamType::MovementId => 4,
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct Variant {
    #[serde(default)]
    pub params: Vec<ParamDef>,
    #[serde(default)]
    pub desc: Option<String>,
    #[serde(default)]
    pub condition: Option<String>,
    #[serde(default)]
    pub expansion: Option<Vec<String>>,
    /// Optional arg rewrite for this shape.
    ///
    /// Each entry is parsed as a Rotom expression after `$param` substitution. This runs after the
    /// shape is chosen and its defaults have been applied.
    #[serde(default)]
    pub emit_args: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
pub struct Sound {
    pub name: String,
    #[serde(default)]
    pub used_in: Option<String>,
}

/// Derive nitrosfx-generated sound symbols from a decomp sound database.
///
/// `res/sound/*_sound_data.json` lists sound sequences with their file names;
/// the decomp build turns each entry into `#define <guardified fileName>[​_<n>]
/// <index>` (nitrosfx `-symb` output). Those names exist in neither the
/// command database nor any committed header, so resolve them here with
/// nitrosfx's own rule.
///
/// Temporary compatibility until the decomp settles its sound naming (tbd in
/// pret): projects without that file (HGSS, DSPRE) are unaffected.
fn load_nitrosfx_sound_symbols(root: &Path, symbols: &mut SymbolTable) -> usize {
    let Ok(dir) = fs::read_dir(root.join("res/sound")) else {
        return 0;
    };
    let mut added = 0;
    for entry in dir.flatten() {
        let path = entry.path();
        let is_sound_db = path.extension().is_some_and(|ext| ext == "json")
            && path
                .file_stem()
                .is_some_and(|stem| stem.to_string_lossy().ends_with("_sound_data"));
        if !is_sound_db {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(doc) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let Some(seq_info) = doc.get("seqInfo").and_then(|v| v.as_array()) else {
            continue;
        };
        for (name, id) in nitrosfx_sound_symbols(seq_info) {
            symbols.insert_define(name, id);
            added += 1;
        }
    }
    added
}

/// Map `seqInfo` entries to `(symbol, sound id)` with nitrosfx's FNAME rule:
/// the guardified file name, suffixed with `_<n>` for the (n+1)-th entry
/// sharing it, valued at the entry index.
fn nitrosfx_sound_symbols(seq_info: &[serde_json::Value]) -> Vec<(String, i64)> {
    let mut repeats: HashMap<&str, usize> = HashMap::new();
    let mut out = Vec::new();
    for (index, entry) in seq_info.iter().enumerate() {
        let Some(file_name) = entry.get("fileName").and_then(|v| v.as_str()) else {
            continue;
        };
        if file_name.is_empty() {
            continue;
        }
        let repeat = repeats.entry(file_name).or_insert(0);
        let mut symbol: String = file_name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        if *repeat > 0 {
            symbol.push('_');
            symbol.push_str(&repeat.to_string());
        }
        *repeat += 1;
        out.push((symbol, index as i64));
    }
    out
}

impl DatabaseV2 {
    pub fn load<P: AsRef<Path>>(path: P) -> Result<Self, CompileError> {
        let path = path.as_ref();
        let contents = std::fs::read_to_string(path).map_err(|e| CompileError::Database {
            message: format!("Failed to read database file '{}': {}", path.display(), e),
        })?;

        let db: DatabaseV2 =
            serde_json::from_str(&contents).map_err(|e| CompileError::Database {
                message: format!("Failed to parse database JSON '{}': {}", path.display(), e),
            })?;

        Ok(db)
    }

    pub fn game_family(&self) -> Option<GameFamily> {
        game_family_from_hint(&self.meta.version)
    }

    /// Return whether a command resolves to a global-script launch opcode.
    ///
    /// Opcodes 19 and 20 launch a script through the global range table in
    /// `DPPt` and `HGSS`. Resolving first covers canonical, legacy, and `ScrCmd_*`
    /// names without hard-coding each database's spelling.
    pub fn is_global_script_call(&self, name: &str) -> bool {
        self.get_script_cmd(name)
            .is_ok_and(|command| matches!(command.id, Some(19 | 20)))
    }

    /// Resolves a legacy (DSPRE) command name to its canonical command.
    fn get_by_legacy_name(&self, name: &str) -> Option<&Command> {
        let canonical = self.id_index().legacy.get(name)?;
        self.commands.get(canonical)
    }

    /// Resolves a command by name, first checking the command map directly, then legacy names, and finally script command aliases, such as placeholder names or dummy commands.
    pub fn get_command(&self, name: &str) -> ParseResult<&Command> {
        if let Some(cmd) = self.commands.get(name) {
            return Ok(cmd);
        }

        if let Some(cmd) = self.get_by_legacy_name(name) {
            return Ok(cmd);
        }

        if let Some((_, cmd)) = self.get_script_cmd_by_alias(name) {
            return Ok(cmd);
        }

        Err(database_error(format!(
            "Command '{}' not found in database",
            name
        )))
    }

    pub fn get_script_cmd(&self, name: &str) -> ParseResult<&Command> {
        match self
            .commands
            .get(name)
            .filter(|cmd| cmd.cmd_type == CommandType::ScriptCmd)
        {
            Some(cmd) => Ok(cmd),
            None => {
                if let Some(cmd) = self
                    .get_by_legacy_name(name)
                    .filter(|cmd| cmd.cmd_type == CommandType::ScriptCmd)
                {
                    Ok(cmd)
                } else if let Some((_, cmd)) = self.get_script_cmd_by_alias(name) {
                    Ok(cmd)
                } else {
                    Err(database_error(format!(
                        "Command '{}' not found in database",
                        name
                    )))
                }
            }
        }
    }

    pub fn get_movement(&self, name: &str) -> Result<&Command, CompileError> {
        match self
            .commands
            .get(name)
            .filter(|cmd| cmd.cmd_type == CommandType::Movement)
        {
            Some(cmd) => Ok(cmd),
            None => {
                if let Some(cmd) = self
                    .get_by_legacy_name(name)
                    .filter(|cmd| cmd.cmd_type == CommandType::Movement)
                {
                    Ok(cmd)
                } else {
                    Err(database_error(format!(
                        "Movement '{}' not found in database",
                        name
                    )))
                }
            }
        }
    }

    pub fn script_commands(&self) -> impl Iterator<Item = (&String, &Command)> {
        self.commands
            .iter()
            .filter(|(_, cmd)| cmd.cmd_type == CommandType::ScriptCmd)
    }

    pub fn movements(&self) -> impl Iterator<Item = (&String, &Command)> {
        self.commands
            .iter()
            .filter(|(_, cmd)| cmd.cmd_type == CommandType::Movement)
    }

    fn id_index(&self) -> &CommandIdIndex {
        self.id_index.get_or_init(|| {
            let mut index = CommandIdIndex::default();
            for (name, cmd) in &self.commands {
                if let Some(legacy) = &cmd.legacy_name {
                    index
                        .legacy
                        .entry(legacy.clone())
                        .or_insert_with(|| name.clone());
                }
                let Some(id) = cmd.id else { continue };
                match cmd.cmd_type {
                    CommandType::ScriptCmd => {
                        index.script.entry(id).or_insert_with(|| name.clone());
                    }
                    CommandType::Movement => {
                        index.movement.entry(id).or_insert_with(|| name.clone());
                    }
                    _ => {}
                }
            }
            index
        })
    }

    pub fn get_script_cmd_by_id(&self, id: u16) -> Option<(&String, &Command)> {
        let name = self.id_index().script.get(&id)?;
        self.commands.get_key_value(name.as_str())
    }

    pub fn get_script_cmd_by_alias(&self, name: &str) -> Option<(&String, &Command)> {
        if self
            .commands
            .get(name)
            .is_some_and(|cmd| cmd.cmd_type == CommandType::ScriptCmd)
        {
            return None;
        }

        if let Some(suffix) = name.strip_prefix("ScrCmd_")
            && !suffix.is_empty()
        {
            let id = match self.game_family() {
                Some(GameFamily::HGSS) if suffix.chars().all(|c| c.is_ascii_digit()) => {
                    suffix.parse::<u16>().ok()
                }
                Some(GameFamily::HGSS) => None,
                _ => {
                    let hex_suffix = suffix.rsplit('_').next().unwrap_or(suffix);
                    if hex_suffix.is_empty() {
                        None
                    } else {
                        u16::from_str_radix(hex_suffix, 16).ok()
                    }
                }
            };

            if let Some(id) = id {
                return self.get_script_cmd_by_id(id);
            }
        }

        if let Some(suffix) = name.strip_prefix("Dummy") {
            let id = match self.game_family() {
                Some(GameFamily::HGSS) if suffix.chars().all(|c| c.is_ascii_digit()) => {
                    suffix.parse::<u16>().ok()
                }
                Some(GameFamily::HGSS) => None,
                _ if !suffix.is_empty() => u16::from_str_radix(suffix, 16).ok(),
                _ => None,
            };

            if let Some(id) = id {
                return self.get_script_cmd_by_id(id);
            }
        }

        None
    }

    pub fn get_movement_by_id(&self, id: u16) -> Option<(&String, &Command)> {
        let name = self.id_index().movement.get(&id)?;
        self.commands.get_key_value(name.as_str())
    }
}

impl Command {
    /// Pick which param list this call should use.
    ///
    /// Order:
    /// 1. first-arg `const` variants
    /// 2. conditional variants in DB order, with `else` as the fallback
    /// 3. the base `params`
    ///
    /// The returned params are the ones used to check the call. Defaults run on that shape later,
    /// and `emit_args` may rewrite the result afterward.
    ///
    /// For macros, [`ResolvedCommandShape::macro_expansion`] lists template lines consistent with
    /// the chosen variant (falling back to [`Command::expansion`]).
    pub fn resolve_source_call_shape(
        &self,
        first_arg_u8: Option<u8>,
        mut eval_condition: impl FnMut(&str, &[ParamDef]) -> bool,
    ) -> ResolvedCommandShape<'_> {
        if let Some(variants) = &self.variants {
            if let Some(mode) = first_arg_u8 {
                for variant in variants {
                    if variant.matches_first_param_const(mode) {
                        return ResolvedCommandShape {
                            params: variant.source_params_or(&self.params),
                            emit_args: variant.emit_args.as_deref(),
                            macro_expansion: variant.expansion.as_ref().or(self.expansion.as_ref()),
                        };
                    }
                }
            }

            for variant in variants {
                let Some(condition) = variant.condition.as_deref() else {
                    continue;
                };

                if condition == "else"
                    || eval_condition(condition, variant.source_params_or(&self.params))
                {
                    return ResolvedCommandShape {
                        params: variant.source_params_or(&self.params),
                        emit_args: variant.emit_args.as_deref(),
                        macro_expansion: variant.expansion.as_ref().or(self.expansion.as_ref()),
                    };
                }
            }
        }

        ResolvedCommandShape {
            params: &self.params,
            emit_args: None,
            macro_expansion: self.expansion.as_ref(),
        }
    }

    pub fn is_macro(&self) -> bool {
        self.cmd_type == CommandType::Macro
    }

    pub fn get_variant_params(&self, mode: u8) -> &[ParamDef] {
        if let Some(variants) = &self.variants {
            for variant in variants {
                if let Some(first_param) = variant.params.first()
                    && let Some(const_val) = &first_param.const_value
                    && const_val.parse::<u8>().ok() == Some(mode)
                {
                    return &variant.params;
                }
            }
        }
        &self.params
    }

    pub fn has_variants(&self) -> bool {
        self.variants.is_some()
    }

    pub fn params_size(&self) -> usize {
        self.params.iter().map(|p| p.param_type.size()).sum()
    }
}

impl Variant {
    fn source_params_or<'a>(&'a self, default: &'a [ParamDef]) -> &'a [ParamDef] {
        if self.params.is_empty() {
            default
        } else {
            &self.params
        }
    }

    fn matches_first_param_const(&self, mode: u8) -> bool {
        self.params
            .first()
            .and_then(|param| param.const_value.as_deref())
            .and_then(|value| value.parse::<u8>().ok())
            == Some(mode)
    }
}

// ============================================================================
// Constants Database
// ============================================================================

/// Central repository for all named constants (built-in, DSPRE, and Decomp)
#[derive(Clone)]
pub struct ConstantDb {
    /// Manual and built-in constants: name -> value.
    /// Shared between per-file clones; written through `Arc::make_mut` while loading.
    constants: Arc<HashMap<String, i32>>,
    /// Decomp project root for include resolution
    uxie_project_root: Option<PathBuf>,
    /// Base Uxie symbol table loaded for the whole decomp project
    uxie_base_symbols: Option<Arc<SymbolTable>>,
    /// Active Uxie symbol table, optionally extended with file-local constants.
    /// Shared with clones until one of them replaces or extends it.
    uxie_symbols: Option<Arc<SymbolTable>>,
    /// Shared Arc to workspace's `message_ids`. Wired at compile session setup.
    /// Inserts from `load_archive_into_cache` are visible across all clones.
    message_ids: Arc<DashMap<String, (u16, u16)>>,
}

impl std::fmt::Debug for ConstantDb {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConstantDb")
            .field("constants_len", &self.constants.len())
            .field("uxie_project_root", &self.uxie_project_root)
            .field(
                "uxie_base_symbol_count",
                &self
                    .uxie_base_symbols
                    .as_ref()
                    .map(|s| s.get_all_defines().len()),
            )
            .field(
                "uxie_symbol_count",
                &self
                    .uxie_symbols
                    .as_ref()
                    .map(|s| s.get_all_defines().len()),
            )
            .finish_non_exhaustive()
    }
}

impl Default for ConstantDb {
    fn default() -> Self {
        Self::new()
    }
}

impl ConstantDb {
    pub fn new() -> Self {
        ConstantDb {
            constants: Arc::new(HashMap::new()),
            uxie_project_root: None,
            uxie_base_symbols: None,
            uxie_symbols: None,
            message_ids: Arc::new(DashMap::new()),
        }
    }

    /// Wire the shared message-ID map from the workspace.
    ///
    /// Must be called before any `clone_for_script` so all per-file clones
    /// share the same allocation and see lazy-loaded IDs immediately.
    pub fn set_message_ids(&mut self, ids: Arc<DashMap<String, (u16, u16)>>) {
        self.message_ids = ids;
    }

    pub fn load_from_db(&mut self, db: &DatabaseV2) -> usize {
        let mut count = 0;
        let constants = Arc::make_mut(&mut self.constants);

        constants.insert("TRUE".to_string(), 1);
        constants.insert("FALSE".to_string(), 0);
        count += 2;

        constants.insert("VARS_START".to_string(), 0x4000);
        count += 1;

        for i in 0..=5 {
            if let Some(op) = ComparisonOperator::from_id(i) {
                constants.insert(op.as_str().to_string(), i32::from(i));
                count += 1;
            }
        }

        for (id_str, name) in &db.overworld_directions {
            if let Ok(id) = id_str.parse::<i32>() {
                constants.insert(name.clone(), id);
                count += 1;
            }
        }

        for (id_str, name) in &db.special_overworlds {
            if let Ok(id) = id_str.parse::<i32>() {
                constants.insert(name.clone(), id);
                count += 1;
            }
        }

        for (id_str, sound) in &db.sounds {
            if let Ok(id) = id_str.parse::<i32>() {
                constants.insert(sound.name.clone(), id);
                count += 1;
            }
        }

        count
    }

    pub fn load_json<P: AsRef<Path>>(&mut self, path: P) -> Result<usize, CompileError> {
        let path = path.as_ref();
        let contents = std::fs::read_to_string(path).map_err(|e| CompileError::Database {
            message: format!("Failed to read constants file '{}': {}", path.display(), e),
        })?;

        let raw: HashMap<String, String> =
            serde_json::from_str(&contents).map_err(|e| CompileError::Database {
                message: format!("Failed to parse constants JSON '{}': {}", path.display(), e),
            })?;

        let mut count = 0;
        let constants = Arc::make_mut(&mut self.constants);
        for (id_str, name) in raw {
            if let Ok(id) = id_str.parse::<i32>() {
                constants.insert(name, id);
                count += 1;
            }
        }

        Ok(count)
    }

    pub fn load_directory<P: AsRef<Path>>(&mut self, dir: P) -> Result<usize, CompileError> {
        let dir = dir.as_ref();
        let mut total = 0;
        let mut errors: Vec<String> = Vec::new();

        if !dir.exists() || !dir.is_dir() {
            return Ok(0);
        }

        let entries = std::fs::read_dir(dir).map_err(|e| CompileError::Database {
            message: format!("Failed to read directory '{}': {}", dir.display(), e),
        })?;

        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    errors.push(format!(
                        "failed to read directory entry in '{}': {}",
                        dir.display(),
                        e
                    ));
                    continue;
                }
            };
            let path = entry.path();
            if path.extension().is_some_and(|e| e == "json") {
                let filename = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if filename.contains("_v2") || filename == "commands.json" {
                    continue;
                }
                match self.load_json(&path) {
                    Ok(count) => {
                        total += count;
                    }
                    Err(e) => {
                        errors.push(format!("{}: {}", path.display(), e));
                    }
                }
            }
        }

        if errors.is_empty() {
            Ok(total)
        } else {
            const MAX_ERRORS_IN_MESSAGE: usize = 5;
            let shown_errors: Vec<&str> = errors
                .iter()
                .take(MAX_ERRORS_IN_MESSAGE)
                .map(String::as_str)
                .collect();
            let mut message = format!(
                "Failed to load one or more constants JSON files from '{}'. Loaded {} constants before failure(s): {}",
                dir.display(),
                total,
                shown_errors.join("; "),
            );
            if errors.len() > MAX_ERRORS_IN_MESSAGE {
                use std::fmt::Write;
                let _ = write!(
                    message,
                    "; and {} additional error(s)",
                    errors.len() - MAX_ERRORS_IN_MESSAGE
                );
            }
            Err(CompileError::Database { message })
        }
    }

    pub fn load_decomp_project<P: AsRef<Path>>(&mut self, root: P) -> Result<usize, CompileError> {
        let root = root.as_ref();
        let ws = uxie::Workspace::open_decomp(root).map_err(|e| CompileError::Database {
            message: format!("Failed to open decomp project via Uxie: {}", e),
        })?;

        Ok(self.load_decomp_symbols(root, (*ws.symbols).clone()))
    }

    pub fn load_decomp_symbols<P: AsRef<Path>>(
        &mut self,
        root: P,
        mut symbols: SymbolTable,
    ) -> usize {
        symbols.add_dspre_aliases();
        // Temporary compatibility, see `load_nitrosfx_sound_symbols`.
        load_nitrosfx_sound_symbols(root.as_ref(), &mut symbols);
        let count = symbols.get_all_defines().len();
        let shared = Arc::new(symbols);
        self.uxie_project_root = Some(root.as_ref().to_path_buf());
        self.uxie_base_symbols = Some(Arc::clone(&shared));
        self.uxie_symbols = Some(shared);
        count
    }

    /// Merge DSPRE workspace symbols into this constant database.
    ///
    /// Unlike decomp symbols, these remain flat in `uxie_symbols` so per-file
    /// clones keep DSPRE archive constants without creating a decomp include
    /// overlay.
    pub fn load_dspre_symbols(&mut self, mut symbols: SymbolTable) -> usize {
        symbols.add_dspre_aliases();
        let count = symbols.get_all_defines().len();
        if let Some(existing) = &mut self.uxie_symbols {
            Arc::make_mut(existing).extend(symbols);
        } else {
            self.uxie_symbols = Some(Arc::new(symbols));
        }
        count
    }

    /// Load named constants from the archives for `family` and `language` under `root`.
    ///
    /// Add the constants to this database and return the number loaded.
    /// Missing archives are skipped. Archive encryption keys are not used.
    pub fn load_dspre_text_archives<P: AsRef<Path>>(
        &mut self,
        root: P,
        family: GameFamily,
        language: GameLanguage,
    ) -> Result<usize, CompileError> {
        let archives_dir = root.as_ref().join("expanded/textArchives");
        if !archives_dir.is_dir() {
            return Ok(0);
        }

        let bank_ids = TextBankIds::for_game(family, language);
        let mut symbols = SymbolTable::default();
        let mut total = 0;

        for (archive_id, prefix, index_suffix_width) in [
            (bank_ids.items, "ITEM_", None),
            (bank_ids.species, "SPECIES_", None),
            (bank_ids.locations, "LOCATION_", None),
            (bank_ids.trainers, "TRAINER_", Some(3)),
            (bank_ids.trainer_classes, "TRAINER_CLASS_", None),
            (bank_ids.moves, "MOVE_", None),
            (bank_ids.sounds, "SEQ_", None),
        ] {
            let path = archives_dir.join(format!("{archive_id:04}.json"));
            if !path.is_file() {
                continue;
            }

            if archive_id == bank_ids.sounds {
                // DP has 829 rows, with placeholders in the Western releases.
                // Keep the DB sound constants for unsupported sound ID mappings.
                match symbols.load_dspre_sound_archive_constants(&path, language) {
                    Ok(n) => total += n,
                    Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {}
                    Err(e) => {
                        return Err(CompileError::Database {
                            message: format!(
                                "Failed to load DSPRE sound archive constants from '{}': {}",
                                path.display(),
                                e
                            ),
                        });
                    }
                }
                continue;
            }

            total += symbols
                .load_text_bank_json_constants(&path, prefix, index_suffix_width, language)
                .map_err(|e| CompileError::Database {
                    message: format!(
                        "Failed to load DSPRE text archive constants from '{}': {}",
                        path.display(),
                        e
                    ),
                })?;
        }

        if total == 0 {
            return Ok(0);
        }

        symbols.add_dspre_aliases();

        if let Some(existing) = &mut self.uxie_symbols {
            Arc::make_mut(existing).extend(symbols);
        } else {
            self.uxie_symbols = Some(Arc::new(symbols));
        }

        Ok(total)
    }

    /// Load file-local constants for a specific source file using Uxie's include handling.
    ///
    /// When a workspace is loaded, this follows the file's `#include`s and lets Uxie handle
    /// special cases like per-map event headers. The resulting symbol table replaces the current
    /// Uxie symbols for this `ConstantDb` instance.
    pub fn load_script_constants<Q: AsRef<Path>>(
        &mut self,
        script_path: Q,
    ) -> Result<(), CompileError> {
        let script_path = script_path.as_ref();
        if !script_path.is_file() {
            return Ok(());
        }

        let Some(project_root) = &self.uxie_project_root else {
            return Ok(());
        };
        let Some(base_symbols) = &self.uxie_base_symbols else {
            return Ok(());
        };

        let include_dirs = Self::decomp_include_dirs(project_root);
        let mut collected = SymbolTable::with_parent(Arc::clone(base_symbols));
        let mut unresolved_include_handler = |table: &mut SymbolTable,
                                              parent_dir: &Path,
                                              include_dirs: &[PathBuf],
                                              include_path: &str|
         -> std::io::Result<bool> {
            Self::handle_unresolved_decomp_include(table, parent_dir, include_dirs, include_path)
        };

        collected
            .load_recursive_with_handler(
                script_path,
                &include_dirs,
                Some(&mut unresolved_include_handler),
            )
            .map_err(|e| CompileError::Database {
                message: format!(
                    "Failed to collect file-local constants via Uxie for '{}': {}",
                    script_path.display(),
                    e
                ),
            })?;

        self.uxie_symbols = Some(Arc::new(collected));
        Ok(())
    }

    /// Apply `#include` and `#define` directives from a parsed Rotom AST directly.
    ///
    /// Builds Uxie `CInclude`/`CDefine` structs from the AST items and passes
    /// them to `SymbolTable::load_c_directives`.  Uxie handles all evaluation,
    /// recursive loading, and caching — no re-parsing or reimplementation.
    pub fn apply_directives(
        &mut self,
        script_dir: &Path,
        source: &str,
        items: &[crate::compiler::ast::Statement],
    ) -> Result<(), CompileError> {
        let Some(project_root) = &self.uxie_project_root else {
            return Ok(());
        };
        let Some(base_symbols) = &self.uxie_base_symbols else {
            return Ok(());
        };

        let include_dirs = Self::decomp_include_dirs(project_root);
        let mut collected = SymbolTable::with_parent(Arc::clone(base_symbols));

        let uxie_includes: Vec<uxie::c_parser::includes::CInclude> = items
            .iter()
            .filter_map(|s| match &s.node {
                crate::compiler::ast::StatementKind::Include { path } => {
                    Some(uxie::c_parser::includes::CInclude {
                        path: path.clone(),
                        is_system: false,
                    })
                }
                _ => None,
            })
            .collect();

        let uxie_defines: Vec<uxie::c_parser::defines::CDefine> = items
            .iter()
            .filter_map(|s| match &s.node {
                crate::compiler::ast::StatementKind::Define { name, value } => {
                    let raw_value = &source[value.span.clone()];
                    Some(uxie::c_parser::defines::CDefine {
                        name: name.clone(),
                        value: raw_value.to_string(),
                        resolved: None,
                    })
                }
                _ => None,
            })
            .collect();

        let mut unresolved_include_handler = |table: &mut SymbolTable,
                                              parent_dir: &Path,
                                              include_dirs: &[PathBuf],
                                              include_path: &str|
         -> std::io::Result<bool> {
            Self::handle_unresolved_decomp_include(table, parent_dir, include_dirs, include_path)
        };

        collected
            .load_c_directives_with_handler(
                &uxie_defines,
                &uxie_includes,
                script_dir,
                &include_dirs,
                Some(&mut unresolved_include_handler),
            )
            .map_err(|e| CompileError::Database {
                message: format!(
                    "Failed to apply directives from '{}': {}",
                    script_dir.display(),
                    e
                ),
            })?;

        self.uxie_symbols = Some(Arc::new(collected));
        Ok(())
    }

    fn handle_unresolved_decomp_include(
        table: &mut SymbolTable,
        parent_dir: &Path,
        include_dirs: &[PathBuf],
        include_path: &str,
    ) -> std::io::Result<bool> {
        if Self::try_load_decomp_events_include_json(table, parent_dir, include_dirs, include_path)?
        {
            return Ok(true);
        }

        if SymbolTable::try_load_generated_header_fallback(
            table,
            parent_dir,
            include_dirs,
            include_path,
        )? {
            return Ok(true);
        }

        if SymbolTable::try_load_text_bank_include_json(
            table,
            parent_dir,
            include_dirs,
            include_path,
        )? {
            return Ok(true);
        }

        if SymbolTable::try_load_gmm_fallback(table, parent_dir, include_dirs, include_path)? {
            return Ok(true);
        }

        Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!(
                "Unresolved include '{}' (searched from {})",
                include_path,
                parent_dir.display()
            ),
        ))
    }

    /// Clone the constant database and apply file-local constants for one source file.
    pub fn clone_for_script<Q: AsRef<Path>>(&self, script_path: Q) -> Result<Self, CompileError> {
        let mut cloned = Self {
            constants: self.constants.clone(),
            uxie_project_root: self.uxie_project_root.clone(),
            uxie_base_symbols: self.uxie_base_symbols.clone(),
            // Decomp projects use uxie_base_symbols globally and create a
            // file-local overlay in load_script_constants.  DSPRE projects
            // store everything in uxie_symbols, so we must preserve it.
            uxie_symbols: if self.uxie_base_symbols.is_some() {
                None
            } else {
                self.uxie_symbols.clone()
            },
            message_ids: self.message_ids.clone(), // Arc clone — cheap, shares the same DashMap
        };
        cloned.load_script_constants(script_path)?;
        Ok(cloned)
    }

    pub fn loaded_script_file_paths(&self) -> Vec<PathBuf> {
        self.uxie_symbols
            .as_ref()
            .map(|symbols| symbols.loaded_file_paths())
            .unwrap_or_default()
    }

    pub fn load_map_events<P: AsRef<Path>, Q: AsRef<Path>>(
        &mut self,
        decomp_root: P,
        script_path: Q,
    ) -> Result<(), CompileError> {
        if self.uxie_project_root.is_some() {
            return self.load_script_constants(script_path);
        }

        let Some(script_name) = script_path.as_ref().file_stem().and_then(|s| s.to_str()) else {
            return Ok(());
        };

        let Some(map_name) = script_name.strip_prefix("scripts_") else {
            return Ok(());
        };

        let events_json = decomp_root
            .as_ref()
            .join("res")
            .join("field")
            .join("events")
            .join(format!("events_{}.json", map_name));

        if !events_json.exists() {
            return Ok(());
        }

        if let Some(symbols) = &mut self.uxie_symbols {
            Arc::make_mut(symbols)
                .load_events_json(&events_json)
                .map_err(|e| CompileError::Database {
                    message: format!("Failed to load map events JSON: {}", e),
                })?;
        }
        Ok(())
    }

    fn decomp_include_dirs(project_root: &Path) -> Vec<PathBuf> {
        vec![
            project_root.to_path_buf(),
            project_root.join("include"),
            project_root.join("generated"),
            project_root.join("res/field/scripts"),
            project_root.join("asm"),
            project_root.join("files"),
        ]
    }

    fn try_load_decomp_events_include_json(
        table: &mut SymbolTable,
        parent_dir: &Path,
        include_dirs: &[PathBuf],
        include_path: &str,
    ) -> std::io::Result<bool> {
        if !include_path.contains("res/field/events/")
            || !include_path.to_ascii_lowercase().ends_with(".h")
        {
            return Ok(false);
        }

        let json_path_str = include_path.replace(".h", ".json");
        let json_rel = parent_dir.join(&json_path_str);
        if json_rel.exists() {
            table.load_events_json(&json_rel)?;
            return Ok(true);
        }

        for dir in include_dirs {
            let json_path = dir.join(&json_path_str);
            if json_path.exists() {
                table.load_events_json(&json_path)?;
                return Ok(true);
            }
        }

        Ok(false)
    }

    pub fn get(&self, name: &str) -> Option<i32> {
        if let Some(val) = self.constants.get(name) {
            return Some(*val);
        }

        if let Some(symbols) = &self.uxie_symbols
            && let Some(val) = symbols.resolve_constant(name)
        {
            return Some(val as i32);
        }

        // message_ids is populated lazily by workspace::load_archive_into_cache
        // (warm step) or eagerly by load_text_bank_json for decomp.
        if let Some(entry) = self.message_ids.get(name) {
            return Some(i32::from(entry.value().1)); // .1 = msg_index
        }

        None
    }

    pub fn evaluate_expression(&self, expr: &str) -> Option<i32> {
        let expr = expr.trim();
        if expr.is_empty() {
            return None;
        }

        if let Some(symbols) = &self.uxie_symbols
            && let Some(val) = symbols.evaluate_expression(expr)
            && let Ok(val) = i32::try_from(val)
        {
            return Some(val);
        }

        let exprs: HashMap<String, String> = HashMap::new();
        let resolved: HashMap<String, i64> = HashMap::new();
        let cache: dashmap::DashMap<String, i64> = dashmap::DashMap::new();
        let parent_resolver = |name: &str| self.get(name).map(i64::from);

        eval_expr_with_parent(expr, &exprs, &resolved, &cache, &parent_resolver)
            .and_then(|val| i32::try_from(val).ok())
    }

    /// Resolve a numeric value back to a constant name belonging to a specific
    /// semantic family (e.g. `ITEM_`, `SPECIES_`, `SEQ_`).
    pub fn resolve_value_to_name(
        &self,
        value: i64,
        family: uxie::ConstantFamily,
    ) -> Option<String> {
        self.uxie_symbols
            .as_ref()
            .and_then(|s| s.resolve_name_in_family(value, family))
    }

    /// The text bank stem loaded for this file by `apply_directives`.
    ///
    /// Returns e.g. `"acuity_cavern"` when the file included
    /// `res/text/bank/acuity_cavern.h`.  `None` if no text bank was included.
    pub fn text_bank_stem(&self) -> Option<&str> {
        self.uxie_symbols.as_ref()?.loaded_text_bank_stems().next()
    }

    pub fn len(&self) -> usize {
        let uxie_count = self
            .uxie_symbols
            .as_ref()
            .map_or(0, |s| s.get_all_defines().len());
        self.constants.len() + uxie_count
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Return all known constant names for completion/symbol listing.
    pub fn constant_names(&self) -> Vec<String> {
        let mut names: HashSet<String> = self.constants.keys().cloned().collect();
        if let Some(symbols) = &self.uxie_symbols {
            names.extend(symbols.get_all_defines().into_keys());
        }
        let mut sorted: Vec<String> = names.into_iter().collect();
        sorted.sort();
        sorted
    }
}

impl DatabaseV2 {
    /// Load the pinned platinum database for tests.
    pub fn test_platinum() -> &'static Self {
        static DB: std::sync::OnceLock<DatabaseV2> = std::sync::OnceLock::new();
        DB.get_or_init(|| {
            Self::load(Self::test_platinum_path()).expect("failed to load platinum test db")
        })
    }

    /// Path to the pinned platinum database.
    pub fn test_platinum_path() -> PathBuf {
        Self::test_db_root().join("platinum_v2.json")
    }

    /// Load the pinned HGSS database for tests.
    pub fn test_hgss() -> &'static Self {
        static DB: std::sync::OnceLock<DatabaseV2> = std::sync::OnceLock::new();
        DB.get_or_init(|| Self::load(Self::test_hgss_path()).expect("failed to load hgss test db"))
    }

    /// Path to the pinned HGSS database.
    pub fn test_hgss_path() -> PathBuf {
        Self::test_db_root().join("hgss_v2.json")
    }

    /// The scrcmd-database submodule, which this build also embeds.
    pub fn test_db_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scrcmd-database")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};
    use uxie::RomHeader;

    fn test_command(cmd_type: CommandType, id: u16, legacy_name: Option<&str>) -> Command {
        Command {
            cmd_type,
            id: Some(id),
            legacy_name: legacy_name.map(std::string::ToString::to_string),
            description: None,
            params: Vec::new(),
            variants: None,
            expansion: None,
        }
    }

    fn test_db_for_legacy_lookup_with_version(version: &str) -> DatabaseV2 {
        let mut commands = HashMap::new();
        commands.insert(
            "Message".to_string(),
            test_command(CommandType::ScriptCmd, 1, Some("MessageLegacy")),
        );
        commands.insert(
            "WalkUp".to_string(),
            test_command(CommandType::Movement, 2, Some("WalkUpLegacy")),
        );
        commands.insert(
            "RadixTest".to_string(),
            test_command(CommandType::ScriptCmd, 16, Some("RadixTestLegacy")),
        );

        DatabaseV2 {
            meta: DatabaseMeta {
                version: version.to_string(),
                generated_at: None,
                generated_from: None,
                decomp_repo: None,
                decomp_commit: None,
            },
            commands,
            sounds: HashMap::new(),
            overworld_directions: HashMap::new(),
            special_overworlds: HashMap::new(),
            id_index: OnceLock::new(),
        }
    }

    fn test_db_for_legacy_lookup() -> DatabaseV2 {
        test_db_for_legacy_lookup_with_version("test")
    }

    /// nitrosfx FNAME rule: guardified file name, `_<n>` for repeats, valued
    /// at the seqInfo index. Mirrors the `SE_CONFIRM_sseq_3` case (4th
    /// `SE_CONFIRM.sseq` entry = sound id 1500 in pokeplatinum).
    #[test]
    fn nitrosfx_sound_symbols_follow_fname_rule() {
        let seq_info = serde_json::json!([
            {"name": "SEQ_A", "fileName": "SE_ONE.sseq"},
            {"name": ""},
            {"name": "SEQ_B", "fileName": "SE_ONE.sseq"},
            {"name": "SEQ_C", "fileName": "SE-TWO.sseq"},
            {"name": "SEQ_D", "fileName": "SE_ONE.sseq"},
            {"name": "SEQ_E", "fileName": "SE_ONE.sseq"},
        ]);
        let seq_info = seq_info.as_array().unwrap();

        assert_eq!(
            nitrosfx_sound_symbols(seq_info),
            vec![
                ("SE_ONE_sseq".to_string(), 0),
                ("SE_ONE_sseq_1".to_string(), 2),
                ("SE_TWO_sseq".to_string(), 3),
                ("SE_ONE_sseq_2".to_string(), 4),
                ("SE_ONE_sseq_3".to_string(), 5),
            ]
        );
    }

    /// Decomp provenance field names must match what `sync_from_decomp.py`
    /// writes, otherwise fixture consistency checks silently see nothing.
    #[test]
    fn test_meta_deserializes_decomp_provenance() {
        let meta: DatabaseMeta = serde_json::from_str(
            r#"{
                "version": "HeartGold/SoulSilver",
                "decomp_repo": "pret/pokeheartgold",
                "decomp_commit": "9d8b7591f09b65804da2fb2dfd56f320633e0d36"
            }"#,
        )
        .expect("meta should deserialize");

        assert_eq!(meta.decomp_repo.as_deref(), Some("pret/pokeheartgold"));
        assert_eq!(
            meta.decomp_commit.as_deref(),
            Some("9d8b7591f09b65804da2fb2dfd56f320633e0d36")
        );
    }

    #[test]
    fn test_meta_tolerates_missing_decomp_provenance() {
        let meta: DatabaseMeta = serde_json::from_str(r#"{"version": "HeartGold/SoulSilver"}"#)
            .expect("meta should deserialize");

        assert_eq!(meta.decomp_repo, None);
        assert_eq!(meta.decomp_commit, None);
    }

    #[test]
    fn test_comparison_operators() {
        assert_eq!(
            ComparisonOperator::from_id(0),
            Some(ComparisonOperator::Less)
        );
        assert_eq!(
            ComparisonOperator::from_id(1),
            Some(ComparisonOperator::Equal)
        );
        assert_eq!(
            ComparisonOperator::from_id(5),
            Some(ComparisonOperator::Different)
        );
        assert_eq!(ComparisonOperator::from_id(6), None);
    }

    #[test]
    fn test_direction() {
        assert_eq!(Direction::from_id(0), Some(Direction::Up));
        assert_eq!(Direction::from_id(3), Some(Direction::Right));
        assert_eq!(Direction::from_id(4), None);
    }

    #[test]
    fn test_param_size() {
        assert_eq!(ParamType::U8.size(), 1);
        assert_eq!(ParamType::U16.size(), 2);
        assert_eq!(ParamType::U32.size(), 4);
        assert_eq!(ParamType::Label.size(), 4);
        assert_eq!(ParamType::Var.size(), 2);
    }

    #[test]
    fn test_resolve_source_call_shape_macro_expansion_tracks_variant() {
        let when_one_arg = vec!["branch_one".to_string()];
        let when_else = vec!["branch_else".to_string()];
        let fallback_base = vec!["fallback_base".to_string()];
        let cmd = Command {
            cmd_type: CommandType::Macro,
            id: None,
            legacy_name: None,
            description: None,
            params: vec![ParamDef {
                name: "x".to_string(),
                param_type: ParamType::Var,
                const_value: None,
                default: None,
                optional: false,
            }],
            variants: Some(vec![
                Variant {
                    params: vec![],
                    desc: None,
                    condition: Some("1 arg".to_string()),
                    expansion: Some(when_one_arg.clone()),
                    emit_args: None,
                },
                Variant {
                    params: vec![],
                    desc: None,
                    condition: Some("else".to_string()),
                    expansion: Some(when_else.clone()),
                    emit_args: None,
                },
            ]),
            expansion: Some(fallback_base.clone()),
        };

        let one_arg_shape =
            cmd.resolve_source_call_shape(None, |condition, _| condition == "1 arg");
        assert_eq!(one_arg_shape.macro_expansion, Some(&when_one_arg));

        let else_shape = cmd.resolve_source_call_shape(None, |_, _| false);
        assert_eq!(else_shape.macro_expansion, Some(&when_else));

        let cmd_flat = Command {
            variants: None,
            expansion: Some(fallback_base.clone()),
            ..cmd
        };
        let base_shape = cmd_flat.resolve_source_call_shape(None, |_, _| false);
        assert_eq!(base_shape.macro_expansion, Some(&fallback_base));
    }

    #[test]
    fn test_resolve_source_call_shape_const_variant_provides_macro_expansion() {
        let variant_lines = vec!["from_const_variant".to_string()];
        let base_lines = vec!["from_base".to_string()];
        let cmd = Command {
            cmd_type: CommandType::Macro,
            id: None,
            legacy_name: None,
            description: None,
            params: vec![ParamDef {
                name: "mode".to_string(),
                param_type: ParamType::U8,
                const_value: None,
                default: None,
                optional: false,
            }],
            variants: Some(vec![Variant {
                params: vec![ParamDef {
                    name: "mode".to_string(),
                    param_type: ParamType::U8,
                    const_value: Some("2".to_string()),
                    default: None,
                    optional: false,
                }],
                desc: None,
                condition: None,
                expansion: Some(variant_lines.clone()),
                emit_args: None,
            }]),
            expansion: Some(base_lines.clone()),
        };

        let matched = cmd.resolve_source_call_shape(Some(2), |_, _| panic!("no condition eval"));
        assert_eq!(matched.macro_expansion, Some(&variant_lines));

        let unmatched = cmd.resolve_source_call_shape(Some(9), |_, _| false);
        assert_eq!(unmatched.macro_expansion, Some(&base_lines));
    }

    #[test]
    fn test_normalize_command_name() {
        assert_eq!(normalize_command_name("GoToIf"), "gotoif");
        assert_eq!(normalize_command_name("goto_if"), "gotoif");
        assert_eq!(normalize_command_name("APPLY_MOVEMENT"), "applymovement");
    }

    #[test]
    fn test_get_command_resolves_legacy_name() {
        let db = test_db_for_legacy_lookup();
        let cmd = db
            .get_command("MessageLegacy")
            .expect("legacy lookup failed");
        assert_eq!(cmd.id, Some(1));
        assert_eq!(cmd.cmd_type, CommandType::ScriptCmd);
    }

    #[test]
    fn global_script_calls_resolve_canonical_legacy_and_opcode_names() {
        let platinum = DatabaseV2::test_platinum();
        for name in [
            "ScrCmd_Unused_013",
            "ParallelCommonScript",
            "ScrCmd_0013",
            "CallCommonScript",
            "CommonScript",
            "ScrCmd_0014",
        ] {
            assert!(platinum.is_global_script_call(name), "{name}");
        }
        assert!(!platinum.is_global_script_call("ReturnCommonScript"));

        let hgss = DatabaseV2::test_hgss();
        for name in [
            "RunScript",
            "ParallelCommonScript",
            "ScrCmd_19",
            "CallStd",
            "CommonScript",
            "ScrCmd_20",
        ] {
            assert!(hgss.is_global_script_call(name), "{name}");
        }
        assert!(!hgss.is_global_script_call("End"));
    }

    #[test]
    fn test_get_command_resolves_platinum_scrcmd_hex_alias() {
        let db = test_db_for_legacy_lookup_with_version("platinum");
        let cmd = db
            .get_command("ScrCmd_0010")
            .expect("hex scrcmd lookup failed");
        assert_eq!(cmd.id, Some(16));
        assert_eq!(cmd.cmd_type, CommandType::ScriptCmd);
    }

    #[test]
    fn test_get_command_resolves_hgss_scrcmd_decimal_alias() {
        let db = test_db_for_legacy_lookup_with_version("hgss");
        let cmd = db
            .get_command("ScrCmd_16")
            .expect("decimal scrcmd lookup failed");
        assert_eq!(cmd.id, Some(16));
        assert_eq!(cmd.cmd_type, CommandType::ScriptCmd);
    }

    #[test]
    fn test_get_command_rejects_wrong_scrcmd_radix_for_family() {
        let platinum = test_db_for_legacy_lookup_with_version("platinum");
        let hgss = test_db_for_legacy_lookup_with_version("hgss");

        assert!(
            platinum.get_command("ScrCmd_10").is_ok(),
            "platinum accepts hex-compatible ScrCmd aliases"
        );
        assert!(
            hgss.get_command("ScrCmd_000A").is_err(),
            "hgss ScrCmd aliases must be decimal"
        );
        assert!(
            hgss.get_command("ScrCmd_0001").is_ok(),
            "hgss decimal aliases may contain leading zeroes"
        );
    }

    #[test]
    fn test_get_command_resolves_scrcmd_key_style_with_suffix_text() {
        let db = test_db_for_legacy_lookup_with_version("platinum");
        let cmd = db
            .get_command("ScrCmd_Unused_001")
            .expect("ScrCmd_*_<hex> alias lookup failed");
        assert_eq!(cmd.id, Some(1));
        assert_eq!(cmd.cmd_type, CommandType::ScriptCmd);
    }

    #[test]
    fn test_get_command_resolves_dummy_alias() {
        let db = test_db_for_legacy_lookup();
        let cmd = db
            .get_command("Dummy0001")
            .expect("Dummy alias lookup failed");
        assert_eq!(cmd.id, Some(1));
        assert_eq!(cmd.cmd_type, CommandType::ScriptCmd);
    }

    #[test]
    fn test_get_command_resolves_hgss_decimal_dummy_alias() {
        let db = test_db_for_legacy_lookup_with_version("hgss");
        let cmd = db
            .get_command("Dummy16")
            .expect("hgss decimal dummy alias lookup failed");
        assert_eq!(cmd.id, Some(16));
        assert_eq!(cmd.cmd_type, CommandType::ScriptCmd);
    }

    #[test]
    fn test_get_script_cmd_resolves_legacy_name() {
        let db = test_db_for_legacy_lookup();
        let cmd = db
            .get_script_cmd("MessageLegacy")
            .expect("legacy script command lookup failed");
        assert_eq!(cmd.id, Some(1));
        assert_eq!(cmd.cmd_type, CommandType::ScriptCmd);
    }

    #[test]
    fn test_get_script_cmd_resolves_aliases() {
        let db = test_db_for_legacy_lookup_with_version("hgss");
        let cmd = db
            .get_script_cmd("ScrCmd_1")
            .expect("script command alias lookup failed");
        assert_eq!(cmd.id, Some(1));
        assert_eq!(cmd.cmd_type, CommandType::ScriptCmd);
    }

    #[test]
    fn test_get_script_cmd_by_alias_does_not_override_exact_script_cmd_name() {
        let mut db = test_db_for_legacy_lookup_with_version("hgss");
        db.commands.insert(
            "ScrCmd_055".to_string(),
            test_command(CommandType::ScriptCmd, 56, None),
        );
        db.commands.insert(
            "DirectionSignpost".to_string(),
            test_command(CommandType::ScriptCmd, 55, None),
        );

        assert!(
            db.get_script_cmd_by_alias("ScrCmd_055").is_none(),
            "exact script command keys must not be reinterpreted as aliases"
        );
    }

    #[test]
    fn test_get_movement_resolves_legacy_name() {
        let db = test_db_for_legacy_lookup();
        let cmd = db
            .get_movement("WalkUpLegacy")
            .expect("legacy movement lookup failed");
        assert_eq!(cmd.id, Some(2));
        assert_eq!(cmd.cmd_type, CommandType::Movement);
    }

    fn unique_temp_dir(name: &str) -> std::path::PathBuf {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time before UNIX_EPOCH")
            .as_nanos();
        std::env::temp_dir().join(format!("rotom_{}_{}_{}", name, std::process::id(), now))
    }

    #[test]
    fn test_load_directory_reports_invalid_json() {
        let temp_dir = unique_temp_dir("constants_invalid_json");
        fs::create_dir_all(&temp_dir).expect("failed to create temp dir");
        let invalid_json = temp_dir.join("broken.json");
        fs::write(&invalid_json, "{ invalid json").expect("failed to write invalid json");

        let mut constants = ConstantDb::new();
        let result = constants.load_directory(&temp_dir);
        fs::remove_dir_all(&temp_dir).ok();

        let err = result.expect_err("invalid constants JSON should return an error");
        match err {
            CompileError::Database { message } => {
                assert!(
                    message.contains("broken.json"),
                    "error should include failing filename, got: {}",
                    message
                );
            }
            _ => panic!("expected database error"),
        }
    }

    #[test]
    fn test_load_directory_keeps_successes_but_surfaces_failures() {
        let temp_dir = unique_temp_dir("constants_mixed_json");
        fs::create_dir_all(&temp_dir).expect("failed to create temp dir");
        let valid_json = temp_dir.join("ok.json");
        let invalid_json = temp_dir.join("broken.json");
        fs::write(&valid_json, "{\"1\":\"CONST_ONE\"}").expect("failed to write valid json");
        fs::write(&invalid_json, "{ nope").expect("failed to write invalid json");

        let mut constants = ConstantDb::new();
        let result = constants.load_directory(&temp_dir);
        let loaded_value = constants.get("CONST_ONE");
        fs::remove_dir_all(&temp_dir).ok();

        assert_eq!(
            loaded_value,
            Some(1),
            "valid constants should still be loaded before reporting failures"
        );
        assert!(
            result.is_err(),
            "mixed valid/invalid constants should surface an error"
        );
    }

    #[test]
    fn test_load_script_constants_ignores_directory_inputs() {
        let temp_dir = unique_temp_dir("script_constants_directory");
        fs::create_dir_all(&temp_dir).expect("failed to create temp dir");

        let mut constants = ConstantDb::new();
        constants.load_decomp_symbols(&temp_dir, SymbolTable::new());

        constants
            .load_script_constants(&temp_dir)
            .expect("directory inputs should be ignored");

        fs::remove_dir_all(&temp_dir).ok();

        assert!(
            constants.loaded_script_file_paths().is_empty(),
            "a directory must not be recorded as a loaded include"
        );
    }

    #[test]
    fn test_try_load_decomp_events_include_json_loads_event_symbols() {
        let temp_dir = unique_temp_dir("events_include_json");
        let parent_dir = temp_dir.join("res/field/scripts");
        let events_dir = temp_dir.join("res/field/events");
        fs::create_dir_all(&parent_dir).expect("failed to create scripts dir");
        fs::create_dir_all(&events_dir).expect("failed to create events dir");
        fs::write(
            events_dir.join("events_test_map.json"),
            concat!(
                "{\n",
                "  \"object_events\": [\n",
                "    { \"id\": \"LOCALID_HIKER\" },\n",
                "    { \"id\": \"LOCALID_TWIN\" }\n",
                "  ]\n",
                "}\n"
            ),
        )
        .expect("failed to write events json");

        let mut table = SymbolTable::new();
        let loaded = ConstantDb::try_load_decomp_events_include_json(
            &mut table,
            &parent_dir,
            std::slice::from_ref(&temp_dir),
            "res/field/events/events_test_map.h",
        )
        .expect("event include fallback should succeed");

        fs::remove_dir_all(&temp_dir).ok();

        assert!(loaded);
        assert_eq!(table.resolve_constant("LOCALID_HIKER"), Some(0));
        assert_eq!(table.resolve_constant("LOCALID_TWIN"), Some(1));
    }

    #[test]
    fn test_try_load_decomp_events_include_json_ignores_non_event_headers() {
        let temp_dir = unique_temp_dir("non_event_include_json");
        fs::create_dir_all(&temp_dir).expect("failed to create temp dir");
        fs::write(
            temp_dir.join("not_events.json"),
            "{ \"object_events\": [ { \"id\": \"LOCALID_HIKER\" } ] }",
        )
        .expect("failed to write json fixture");

        let mut table = SymbolTable::new();
        let loaded = ConstantDb::try_load_decomp_events_include_json(
            &mut table,
            &temp_dir,
            &[],
            "not_events.h",
        )
        .expect("non-event includes should be ignored");

        fs::remove_dir_all(&temp_dir).ok();

        assert!(!loaded);
        assert_eq!(table.resolve_constant("LOCALID_HIKER"), None);
    }

    #[test]
    fn test_load_decomp_symbols_adds_dspre_nidoran_aliases() {
        let temp_dir = unique_temp_dir("decomp_species_aliases");
        fs::create_dir_all(&temp_dir).expect("failed to create temp dir");

        let mut symbols = SymbolTable::default();
        symbols.insert_define("SPECIES_NIDORAN_F".to_string(), 29);
        symbols.insert_define("SPECIES_NIDORAN_M".to_string(), 32);

        let mut constants = ConstantDb::new();
        let loaded = constants.load_decomp_symbols(&temp_dir, symbols);

        fs::remove_dir_all(&temp_dir).ok();

        assert_eq!(constants.get("SPECIES_NIDORAN_F"), Some(29));
        assert_eq!(constants.get("SPECIES_NIDORAN_M"), Some(32));
        assert_eq!(constants.get("SPECIES_NIDORANF"), Some(29));
        assert_eq!(constants.get("SPECIES_NIDORANM"), Some(32));
        assert!(
            loaded >= 4,
            "expected canonical constants plus the two DSPRE aliases"
        );
    }

    /// Check archive categories and name lookup with shared encryption keys.
    #[test]
    fn test_load_dspre_text_archives_emits_canonicalized_constants() {
        let temp_dir = unique_temp_dir("dspre_text_archives");
        let archives_dir = temp_dir.join("expanded/textArchives");
        fs::create_dir_all(&archives_dir).expect("failed to create textArchives dir");

        fs::write(
            archives_dir.join("0412.json"),
            concat!(
                "{\n",
                "  \"key\": 53262,\n",
                "  \"messages\": [\n",
                "    { \"id\": \"msg_0412_00000\", \"en_US\": \"-----\" },\n",
                "    { \"id\": \"msg_0412_00001\", \"en_US\": \"Farfetch'd\" },\n",
                "    { \"id\": \"msg_0412_00002\", \"en_US\": \"Nidoran♀\" },\n",
                "    { \"id\": \"msg_0412_00003\", \"en_US\": \"Nidoran♂\" }\n",
                "  ]\n",
                "}\n"
            ),
        )
        .expect("failed to write species archive");
        fs::write(
            archives_dir.join("0618.json"),
            concat!(
                "{\n",
                "  \"key\": 53262,\n",
                "  \"messages\": [\n",
                "    { \"id\": \"msg_0618_00000\", \"en_US\": \"{TRAINER_NAME: -}\" },\n",
                "    { \"id\": \"msg_0618_00001\", \"en_US\": \"{TRAINER_NAME:Silver}\" },\n",
                "    { \"id\": \"msg_0618_00002\", \"en_US\": \"{TRAINER_NAME:Amy & Mimi}\" }\n",
                "  ]\n",
                "}\n"
            ),
        )
        .expect("failed to write trainer archive");
        fs::write(
            archives_dir.join("0005.json"),
            r#"{"key": 53262, "messages": [{"id": "msg_0005_00000", "en_US": "HP"}]}"#,
        )
        .expect("failed to write unrelated archive");

        let mut constants = ConstantDb::new();
        let loaded = constants
            .load_dspre_text_archives(&temp_dir, GameFamily::Platinum, GameLanguage::English)
            .expect("failed to load dspre text archives");

        fs::remove_dir_all(&temp_dir).ok();

        assert_eq!(loaded, 7);
        assert_eq!(constants.get("SPECIES_NONE"), Some(0));
        assert_eq!(constants.get("SPECIES_FARFETCHD"), Some(1));
        assert_eq!(constants.get("SPECIES_NIDORAN_F"), Some(2));
        assert_eq!(constants.get("SPECIES_NIDORAN_M"), Some(3));
        assert_eq!(constants.get("SPECIES_NIDORANF"), Some(2));
        assert_eq!(constants.get("SPECIES_NIDORANM"), Some(3));
        assert_eq!(constants.get("TRAINER_NONE"), Some(0));
        assert_eq!(constants.get("TRAINER_SILVER_001"), Some(1));
        assert_eq!(constants.get("TRAINER_AMY_AND_MIMI_002"), Some(2));
        assert_eq!(constants.get("SPECIES_SILVER"), None);
        assert_eq!(constants.get("SPECIES_HP"), None);
        assert_eq!(
            constants.resolve_value_to_name(1, uxie::ConstantFamily::Species),
            Some("SPECIES_FARFETCHD".to_string())
        );
    }

    /// Check sound archive selection with an arbitrary encryption key.
    #[test]
    fn test_load_dspre_text_archives_emits_sound_constants_without_database_sounds() {
        let temp_dir = unique_temp_dir("dspre_sound_archives");
        let archives_dir = temp_dir.join("expanded/textArchives");
        fs::create_dir_all(&archives_dir).expect("failed to create textArchives dir");

        let mut names = vec!["UNUSED".to_string(); 1013];
        names[0] = "PV001".to_string();
        names[1] = "PV".to_string();
        names[2] = "PV-END".to_string();
        names[229] = "LAST-BGM".to_string();
        names[230] = "PL-W012".to_string();
        names[264] = "DUMMY01".to_string();
        names[287] = "DUMMY02".to_string();
        names[380] = "DP-SELECT".to_string();
        let messages: Vec<_> = names
            .into_iter()
            .enumerate()
            .map(|(index, text)| {
                serde_json::json!({
                    "id": format!("msg_0545_{index:05}"),
                    "en_US": text,
                })
            })
            .collect();
        fs::write(
            archives_dir.join("0545.json"),
            serde_json::to_string_pretty(&serde_json::json!({
                "key": 0,
                "messages": messages,
            }))
            .unwrap(),
        )
        .expect("failed to write sound archive");

        let mut constants = ConstantDb::new();
        let loaded = constants
            .load_dspre_text_archives(&temp_dir, GameFamily::Platinum, GameLanguage::English)
            .expect("failed to load dspre sound archive");

        fs::remove_dir_all(&temp_dir).ok();

        assert_eq!(loaded, 1013);
        assert_eq!(constants.get("SEQ_PV001"), Some(1));
        assert_eq!(constants.get("SEQ_LAST_BGM"), Some(1226));
        assert_eq!(constants.get("SEQ_SE_PL_W012"), Some(1350));
        assert_eq!(constants.get("SEQ_DUMMY01"), Some(1384));
        assert_eq!(constants.get("SEQ_DUMMY02"), Some(1407));
        assert_eq!(constants.get("SEQ_SE_DP_SELECT"), Some(1500));
        assert_eq!(constants.get("SEQ_SE_CONFIRM"), Some(1500));
    }

    /// Check constants from the local Platinum sound archive against its scripts.
    #[test]
    #[ignore = "requires local DSPRE fixture tree"]
    fn integration_dspre_platinum_sound_archive_covers_fixture_script_symbols() {
        let root = std::path::Path::new("tests/fixtures/pt_DSPRE_contents");
        assert!(
            root.is_dir(),
            "missing DSPRE fixture tree: {}",
            root.display()
        );

        let mut constants = ConstantDb::new();
        let language = RomHeader::open(root).map_or(GameLanguage::English, |h| h.detect_language());
        constants
            .load_dspre_text_archives(root, GameFamily::Platinum, language)
            .expect("failed to load platinum DSPRE text archives");

        let sound_regex = regex::Regex::new(r"\bSEQ_[A-Z0-9_]+\b").unwrap();
        for entry in fs::read_dir(root.join("expanded/scripts")).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("script") {
                continue;
            }
            let content = fs::read_to_string(&path).unwrap();
            for capture in sound_regex.find_iter(&content) {
                let symbol = capture.as_str();
                assert!(
                    constants.get(symbol).is_some(),
                    "missing platinum DSPRE sound constant '{}' referenced by {}",
                    symbol,
                    path.display()
                );
            }
        }
    }

    /// Check constants from the local HGSS sound archive against its scripts.
    #[test]
    #[ignore = "requires local DSPRE fixture tree"]
    fn integration_dspre_hgss_sound_archive_covers_fixture_script_symbols() {
        let root = std::path::Path::new("tests/fixtures/hg_DSPRE_contents");
        assert!(
            root.is_dir(),
            "missing DSPRE fixture tree: {}",
            root.display()
        );

        let mut constants = ConstantDb::new();
        let language = RomHeader::open(root).map_or(GameLanguage::English, |h| h.detect_language());
        constants
            .load_dspre_text_archives(root, GameFamily::HGSS, language)
            .expect("failed to load hgss DSPRE text archives");

        let sound_regex = regex::Regex::new(r"\bSEQ_[A-Z0-9_]+\b").unwrap();
        for entry in fs::read_dir(root.join("expanded/scripts")).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("script") {
                continue;
            }
            let content = fs::read_to_string(&path).unwrap();
            for capture in sound_regex.find_iter(&content) {
                let symbol = capture.as_str();
                assert!(
                    constants.get(symbol).is_some(),
                    "missing HGSS DSPRE sound constant '{}' referenced by {}",
                    symbol,
                    path.display()
                );
            }
        }
    }

    /// Check constants from local trainer archives against the reference banks.
    #[test]
    #[ignore = "requires local DSPRE fixture tree"]
    fn integration_dspre_trainer_archives_match_shipped_trainer_banks() {
        for (root, expected_bank, family) in [
            (
                std::path::Path::new("tests/fixtures/pt_DSPRE_contents"),
                std::path::Path::new("src/db/trainers.json"),
                GameFamily::Platinum,
            ),
            (
                std::path::Path::new("tests/fixtures/hg_DSPRE_contents"),
                std::path::Path::new("src/db/hgss/trainers.json"),
                GameFamily::HGSS,
            ),
        ] {
            assert!(
                root.is_dir(),
                "missing DSPRE fixture tree: {}",
                root.display()
            );
            assert!(
                expected_bank.is_file(),
                "missing trainer bank fixture: {}",
                expected_bank.display()
            );

            let mut constants = ConstantDb::new();
            let language =
                RomHeader::open(root).map_or(GameLanguage::English, |h| h.detect_language());
            constants
                .load_dspre_text_archives(root, family, language)
                .expect("failed to load DSPRE trainer archive");

            let expected: std::collections::HashMap<String, String> =
                serde_json::from_str(&fs::read_to_string(expected_bank).unwrap()).unwrap();
            for (id, symbol) in expected {
                let id = id.parse::<i32>().unwrap();
                assert_eq!(
                    constants.get(&symbol),
                    Some(id),
                    "trainer symbol '{}' from {} did not resolve to {}",
                    symbol,
                    expected_bank.display(),
                    id
                );
            }
        }
    }

    #[test]
    fn dspre_message_id_resolves_via_constantdb() {
        let dir = tempfile::tempdir().unwrap();
        let archives_dir = dir.path().join("expanded/textArchives");
        std::fs::create_dir_all(&archives_dir).unwrap();
        std::fs::write(
            archives_dir.join("0199.json"),
            r#"{"messages": [
                {"id": "msg_0199_00000", "en_US": "Hello"},
                {"id": "msg_0199_00001", "en_US": "World"}
            ]}"#,
        )
        .unwrap();

        let game = uxie::game::Game::Platinum;
        let ws = std::sync::Arc::new(uxie::Workspace::new(dir.path().to_path_buf(), game));
        let mut constants = ConstantDb::new();
        constants.set_message_ids(ws.shared_message_ids());

        ws.ensure_archive_loaded(199).unwrap();

        // Baseline: not yet loaded into message_ids — but ensure_archive_loaded populates it.
        assert_eq!(constants.get("msg_0199_00001"), Some(1));
        assert_eq!(constants.get("msg_0199_00000"), Some(0));

        // Arc sharing: a clone made after wiring also sees the populated map.
        let cloned = constants
            .clone_for_script(dir.path().join("fake.rotom"))
            .unwrap();
        assert_eq!(cloned.get("msg_0199_00001"), Some(1));
    }
}
