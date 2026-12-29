use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::autovar::is_autovar_param;
use crate::compiler::ir::FunctionHeader;
use crate::compiler::ir::{Arg, IrAction, IrFunction, IrOpcode, TopLevelItem};
use crate::database::{Command, DatabaseV2, normalize_command_name};

use super::decomp_error::{DecompileError, DecompileResult};
use super::levelscript::LevelScript;

#[derive(Debug, Clone)]
pub enum ScriptOutput {
    Normal {
        items: Vec<TopLevelItem>,
        jump_table_end_marker_count: u8,
    },
    Levelscript(LevelScript),
}

const JUMP_TABLE_END_MARKER: [u8; 2] = [0x13, 0xFD];
const END_MOVEMENT_OPCODE: u16 = 0xFE;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptType {
    Normal,
    Levelscript,
}

#[derive(Debug, Clone, PartialEq)]
enum LabelKind {
    Script { slot_ids: Vec<u32> },
    Action { id: u32 },
    Internal,
}

#[derive(Debug, Clone)]
struct LabelInfo {
    kind: LabelKind,
    name: String,
}

pub struct Disassembler<'a> {
    db: &'a DatabaseV2,
    bytes: Vec<u8>,

    script_type: ScriptType,
    jump_table_end: usize,
    has_jump_table_marker: bool,
    jump_table_end_marker_count: u8,
    script_slots: BTreeMap<usize, Vec<u32>>,
    symbols: HashMap<usize, LabelInfo>,
    action_offsets: HashSet<usize>,
    action_counter: u32,
}

impl<'a> Disassembler<'a> {
    pub fn new(db: &'a DatabaseV2, bytes: Vec<u8>) -> Self {
        Self {
            db,
            bytes,
            script_type: ScriptType::Normal,
            jump_table_end: 0,
            has_jump_table_marker: false,
            jump_table_end_marker_count: 1,
            script_slots: BTreeMap::new(),
            symbols: HashMap::new(),
            action_offsets: HashSet::new(),
            action_counter: 0,
        }
    }

    /// Detect whether this binary is a normal script or a levelscript.
    ///
    /// Detection logic:
    /// 1. If exactly 4 bytes and all zeros → Empty levelscript
    /// 2. If jump table terminator (0xFD13) is found at 4-byte aligned position → Normal script
    /// 3. If NO terminator AND len >= 7 AND byte[6] != 0 → Levelscript
    /// 4. If NO terminator AND bytes 4 and 5 are zero → Levelscript (cant be a valid address or command)
    /// 5. Otherwise → Normal script (fallback for ~3 broken scripts without terminators)
    fn detect_script_type(&self) -> ScriptType {
        if self.bytes.len() == 4 && self.bytes.iter().all(|&b| b == 0) {
            return ScriptType::Levelscript;
        }

        let has_jump_table_terminator = self.bytes.chunks_exact(4).any(|chunk| {
            chunk[0] == JUMP_TABLE_END_MARKER[0] && chunk[1] == JUMP_TABLE_END_MARKER[1]
        });

        if has_jump_table_terminator {
            return ScriptType::Normal;
        }

        if self.bytes.len() >= 7
            && (self.bytes[6] != 0 || (self.bytes[5] == 0 && self.bytes[4] == 0))
        {
            return ScriptType::Levelscript;
        }

        ScriptType::Normal
    }

    pub fn disassemble(&mut self) -> DecompileResult<ScriptOutput> {
        if self.bytes.len() < 4 {
            return Err(DecompileError::InvalidFormat {
                message: "File too small to contain a valid script".to_string(),
            });
        }

        self.script_type = self.detect_script_type();

        match self.script_type {
            ScriptType::Normal => {
                self.disassemble_normal_script()
                    .map(|(items, count)| ScriptOutput::Normal {
                        items,
                        jump_table_end_marker_count: count,
                    })
            }
            ScriptType::Levelscript => self
                .disassemble_levelscript()
                .map(ScriptOutput::Levelscript),
        }
    }

    fn disassemble_levelscript(&self) -> DecompileResult<LevelScript> {
        LevelScript::from_bytes(&self.bytes)
            .map_err(|message| DecompileError::InvalidFormat { message })
    }

    fn disassemble_normal_script(&mut self) -> DecompileResult<(Vec<TopLevelItem>, u8)> {
        self.parse_jump_table()?;
        self.discover_boundaries();
        self.discover_gap_targets();
        let items = self.disassemble_chunks()?;
        Self::validate_pointer_labels(&items)?;
        Ok((items, self.jump_table_end_marker_count))
    }

    /// Discover targets in unclassified gaps and update the symbol tables.
    fn discover_gap_targets(&mut self) {
        let code_start = self.code_start();

        loop {
            let symbols_before = self.symbols.len();
            let actions_before = self.action_offsets.len();

            let mut all_offsets: BTreeSet<usize> = self.symbols.keys().copied().collect();
            all_offsets.insert(code_start);
            all_offsets.insert(self.bytes.len());
            let offsets: Vec<usize> = all_offsets.into_iter().collect();

            for i in 0..offsets.len().saturating_sub(1) {
                let gap_start = offsets[i];
                let gap_end = offsets[i + 1];

                if gap_start < code_start || gap_start >= gap_end {
                    continue;
                }

                let gap_size = gap_end - gap_start;
                let is_small_zero_padding =
                    gap_size < 4 && self.bytes[gap_start..gap_end].iter().all(|&b| b == 0);
                if is_small_zero_padding {
                    continue;
                }

                let aligned_gap_start = if gap_start.is_multiple_of(2) {
                    gap_start
                } else {
                    gap_start + 1
                };
                if self.action_offsets.contains(&gap_start)
                    || self.has_movement_sequence_at(aligned_gap_start, gap_end)
                {
                    continue;
                }

                let mut cursor = gap_start;
                while cursor < gap_end {
                    let stop = self.discover_targets_from_offset(cursor);
                    if stop <= cursor || stop >= gap_end {
                        break;
                    }

                    let aligned_stop = if stop.is_multiple_of(2) {
                        stop
                    } else {
                        stop + 1
                    };
                    if self.has_movement_sequence_at(aligned_stop, gap_end) {
                        break;
                    }

                    cursor = stop;
                }
            }

            if self.symbols.len() == symbols_before && self.action_offsets.len() == actions_before {
                break;
            }
        }
    }

    fn validate_pointer_labels(items: &[TopLevelItem]) -> DecompileResult<()> {
        let mut defined_labels: HashSet<String> = HashSet::new();
        let mut unresolved_labels: HashSet<String> = HashSet::new();

        for item in items {
            match item {
                TopLevelItem::Function(function) => {
                    for header in &function.headers {
                        defined_labels.insert(header.name.clone());
                    }
                    for instruction in &function.instructions {
                        if let IrOpcode::Label(name) = instruction {
                            defined_labels.insert(name.clone());
                        }
                    }
                }
                TopLevelItem::Action(action) => {
                    defined_labels.insert(action.name.clone());
                }
            }
        }

        for item in items {
            match item {
                TopLevelItem::Function(function) => {
                    for instruction in &function.instructions {
                        if let IrOpcode::Command { args, .. } = instruction {
                            for arg in args {
                                if let Arg::Pointer(name) = arg
                                    && !defined_labels.contains(name)
                                {
                                    unresolved_labels.insert(name.clone());
                                }
                            }
                        }
                    }
                }
                TopLevelItem::Action(action) => {
                    for instruction in &action.instructions {
                        if let IrOpcode::Command { args, .. } = instruction {
                            for arg in args {
                                if let Arg::Pointer(name) = arg
                                    && !defined_labels.contains(name)
                                {
                                    unresolved_labels.insert(name.clone());
                                }
                            }
                        }
                    }
                }
            }
        }

        if unresolved_labels.is_empty() {
            return Ok(());
        }

        let mut unresolved: Vec<String> = unresolved_labels.into_iter().collect();
        unresolved.sort();
        Err(DecompileError::InvalidFormat {
            message: format!(
                "Disassembly emitted unresolved label reference(s): {}",
                unresolved.join(", ")
            ),
        })
    }

    fn find_jump_table_boundary(&self) -> usize {
        let mut entry_count = 0;
        let len = self.bytes.len();

        for i in (0..len).step_by(4) {
            if i + 4 > len {
                break;
            }

            let rel_offset = i32::from_le_bytes([
                self.bytes[i],
                self.bytes[i + 1],
                self.bytes[i + 2],
                self.bytes[i + 3],
            ]);

            let abs_offset = i64::from(rel_offset) + (i as i64) + 4;

            if abs_offset >= 0 && (abs_offset as usize) < len {
                entry_count += 1;
            } else {
                break;
            }
        }

        entry_count * 4
    }

    fn parse_jump_table(&mut self) -> DecompileResult<()> {
        let marker_pos = self
            .bytes
            .windows(2)
            .position(|w| w == JUMP_TABLE_END_MARKER);

        self.has_jump_table_marker = marker_pos.is_some();
        let table_end = marker_pos.unwrap_or_else(|| self.find_jump_table_boundary());
        self.jump_table_end = table_end;

        if let Some(pos) = marker_pos {
            let mut count = 1u8;
            let mut cursor = pos + 2;
            while cursor + 2 <= self.bytes.len()
                && self.bytes[cursor..cursor + 2] == JUMP_TABLE_END_MARKER
                && count < u8::MAX
            {
                count += 1;
                cursor += 2;
            }
            self.jump_table_end_marker_count = count;
        } else {
            self.jump_table_end_marker_count = 0;
        }

        if table_end % 4 != 0 {
            return Err(DecompileError::InvalidFormat {
                message: format!("Jump table size {} is not a multiple of 4", table_end),
            });
        }

        let entry_count = table_end / 4;

        for i in 0..entry_count {
            let entry_offset = i * 4;
            let rel_offset = i32::from_le_bytes([
                self.bytes[entry_offset],
                self.bytes[entry_offset + 1],
                self.bytes[entry_offset + 2],
                self.bytes[entry_offset + 3],
            ]);

            let abs_offset = (rel_offset + ((i as i32 + 1) * 4)) as usize;
            let slot_id = i as u32;

            self.script_slots
                .entry(abs_offset)
                .or_default()
                .push(slot_id);
        }

        for (&offset, slot_ids) in &self.script_slots {
            let name = format!("script_{}", slot_ids[0] + 1);
            self.symbols.insert(
                offset,
                LabelInfo {
                    kind: LabelKind::Script {
                        slot_ids: slot_ids.clone(),
                    },
                    name,
                },
            );
        }

        Ok(())
    }

    fn code_start(&self) -> usize {
        if self.has_jump_table_marker {
            self.jump_table_end + 2 * usize::from(self.jump_table_end_marker_count)
        } else {
            self.jump_table_end
        }
    }

    fn discover_boundaries(&mut self) {
        let code_start = self.code_start();
        let mut pending_jump_targets: Vec<usize> = Vec::new();

        let mut script_starts: Vec<usize> = self.script_slots.keys().copied().collect();
        script_starts.sort_unstable();

        for &start in &script_starts {
            self.scan_function_for_targets(start, &mut pending_jump_targets);
        }

        let mut new_targets_to_scan: Vec<usize> = pending_jump_targets
            .iter()
            .filter(|&&t| t >= code_start && t < self.bytes.len() && !self.symbols.contains_key(&t))
            .copied()
            .collect();

        while !new_targets_to_scan.is_empty() {
            let mut next_round: Vec<usize> = Vec::new();

            for target in new_targets_to_scan {
                if let std::collections::hash_map::Entry::Vacant(e) = self.symbols.entry(target) {
                    e.insert(LabelInfo {
                        kind: LabelKind::Internal,
                        name: format!("label_{:04X}", target),
                    });

                    let mut local_targets: Vec<usize> = Vec::new();
                    self.scan_function_for_targets(target, &mut local_targets);

                    for t in local_targets {
                        if t >= code_start && t < self.bytes.len() && !self.symbols.contains_key(&t)
                        {
                            next_round.push(t);
                        }
                    }
                }
            }

            new_targets_to_scan = next_round;
        }

        for target in pending_jump_targets {
            if target >= code_start && target < self.bytes.len() {
                self.symbols.entry(target).or_insert_with(|| LabelInfo {
                    kind: LabelKind::Internal,
                    name: format!("label_{:04X}", target),
                });
            }
        }

        self.insert_missing_action_symbols();
        self.discover_remaining_targets();
        self.insert_missing_action_symbols();
    }

    fn discover_remaining_targets(&mut self) {
        let code_start = self.code_start();
        let mut missed_targets: Vec<usize> = Vec::new();
        let mut missed_actions: Vec<usize> = Vec::new();

        // Sorted so action ids follow offset order on every run.
        let mut all_starts: Vec<usize> = self.symbols.keys().copied().collect();
        all_starts.sort_unstable();
        for start in all_starts {
            if let Some(info) = self.symbols.get(&start)
                && matches!(info.kind, LabelKind::Action { .. })
            {
                continue;
            }

            let mut pc = start;
            while pc + 2 <= self.bytes.len() {
                let opcode = u16::from_le_bytes([self.bytes[pc], self.bytes[pc + 1]]);

                if let Some((name, cmd)) = self.db.get_script_cmd_by_id(opcode) {
                    let cmd_size = self.command_size_at(pc, cmd);

                    if let Some(target) = self.extract_jump_target(pc, cmd)
                        && target < self.bytes.len()
                        && !self.symbols.contains_key(&target)
                    {
                        if Self::is_action_reference(name) && target.is_multiple_of(2) {
                            missed_actions.push(target);
                        } else if target >= code_start {
                            missed_targets.push(target);
                        }
                    }

                    let is_terminator =
                        Self::is_hard_terminator_name(name) || Self::is_soft_terminator_name(name);
                    pc += 2 + cmd_size;

                    if is_terminator {
                        break;
                    }
                } else {
                    break;
                }
            }
        }

        for target in missed_actions {
            if !self.symbols.contains_key(&target) {
                let id = self.action_counter;
                self.action_counter += 1;
                self.action_offsets.insert(target);
                self.symbols.insert(
                    target,
                    LabelInfo {
                        kind: LabelKind::Action { id },
                        name: format!("action_{}", id),
                    },
                );
            }
        }

        for target in missed_targets {
            self.symbols.entry(target).or_insert_with(|| LabelInfo {
                kind: LabelKind::Internal,
                name: format!("label_{:04X}", target),
            });
        }
    }

    fn scan_function_for_targets(&mut self, start: usize, targets: &mut Vec<usize>) -> usize {
        let mut pc = start;

        while pc + 2 <= self.bytes.len() {
            let opcode = u16::from_le_bytes([self.bytes[pc], self.bytes[pc + 1]]);

            if let Some((name, cmd)) = self.db.get_script_cmd_by_id(opcode) {
                let cmd_size = self.command_size_at(pc, cmd);

                if Self::is_jump_command(name)
                    && let Some(target) = self.extract_jump_target(pc, cmd)
                {
                    targets.push(target);
                }

                if Self::is_action_reference(name)
                    && let Some(action_offset) = self.extract_action_offset(pc, cmd)
                    && action_offset < self.bytes.len()
                    && action_offset.is_multiple_of(2)
                {
                    self.action_offsets.insert(action_offset);
                }

                let is_hard_terminator = Self::is_hard_terminator_name(name);

                pc += 2 + cmd_size;

                if is_hard_terminator && !self.symbols.contains_key(&pc) {
                    break;
                }
            } else {
                break;
            }
        }

        pc
    }

    fn disassemble_chunks(&mut self) -> DecompileResult<Vec<TopLevelItem>> {
        let code_start = self.code_start();

        let mut all_offsets: BTreeSet<usize> = self.symbols.keys().copied().collect();
        all_offsets.insert(code_start);
        all_offsets.insert(self.bytes.len());

        let offsets_vec: Vec<usize> = all_offsets.into_iter().collect();
        let mut items: Vec<TopLevelItem> = Vec::new();

        for i in 0..offsets_vec.len() - 1 {
            let chunk_start = offsets_vec[i];
            let chunk_end = offsets_vec[i + 1];

            if chunk_start < code_start {
                continue;
            }

            if self.action_offsets.contains(&chunk_start) {
                let (action_opt, actual_end) =
                    self.disassemble_action_with_span(chunk_start, chunk_end);
                if let Some(action) = action_opt {
                    items.push(TopLevelItem::Action(action));
                }

                if actual_end < chunk_end {
                    let gap_items = self.recover_gap_items(actual_end, chunk_end)?;
                    items.extend(gap_items);
                }
            } else {
                let (func_opt, actual_end) =
                    self.disassemble_function_with_span(chunk_start, chunk_end)?;
                if let Some(func) = func_opt {
                    items.push(TopLevelItem::Function(func));
                }

                if actual_end < chunk_end {
                    let gap_items = self.recover_gap_items(actual_end, chunk_end)?;
                    items.extend(gap_items);
                }
            }
        }

        Ok(items)
    }

    fn discover_targets_from_offset(&mut self, start: usize) -> usize {
        let code_start = self.code_start();
        let mut pending: Vec<usize> = Vec::new();
        let stop_pc = self.scan_function_for_targets(start, &mut pending);

        let mut new_targets: Vec<usize> = pending
            .iter()
            .filter(|&&t| t >= code_start && t < self.bytes.len() && !self.symbols.contains_key(&t))
            .copied()
            .collect();

        while !new_targets.is_empty() {
            let mut next_round: Vec<usize> = Vec::new();

            for target in new_targets {
                if let std::collections::hash_map::Entry::Vacant(e) = self.symbols.entry(target) {
                    if self.action_offsets.contains(&target) {
                        continue;
                    }
                    e.insert(LabelInfo {
                        kind: LabelKind::Internal,
                        name: format!("label_{:04X}", target),
                    });

                    let mut local_targets: Vec<usize> = Vec::new();
                    self.scan_function_for_targets(target, &mut local_targets);

                    for t in local_targets {
                        if t >= code_start && t < self.bytes.len() && !self.symbols.contains_key(&t)
                        {
                            next_round.push(t);
                        }
                    }
                }
            }

            new_targets = next_round;
        }

        self.insert_missing_action_symbols();
        stop_pc
    }

    fn insert_missing_action_symbols(&mut self) {
        // Sorted so action ids follow offset order on every run.
        let mut pending: Vec<usize> = self.action_offsets.iter().copied().collect();
        pending.sort_unstable();
        for offset in pending {
            if self.symbols.contains_key(&offset) {
                continue;
            }

            let id = self.action_counter;
            self.action_counter += 1;
            self.symbols.insert(
                offset,
                LabelInfo {
                    kind: LabelKind::Action { id },
                    name: format!("action_{}", id),
                },
            );
        }
    }

    fn recover_gap_items(
        &mut self,
        gap_start: usize,
        gap_end: usize,
    ) -> DecompileResult<Vec<TopLevelItem>> {
        if gap_start >= gap_end {
            return Ok(Vec::new());
        }

        let (mut items, movement_end) = self.scan_gap_for_movements(gap_start, gap_end);

        if movement_end < gap_end {
            let tail_size = gap_end - movement_end;
            let is_small_zero_padding =
                tail_size < 4 && self.bytes[movement_end..gap_end].iter().all(|&b| b == 0);
            if !is_small_zero_padding {
                self.discover_targets_from_offset(movement_end);
                let (func_opt, actual_end) =
                    self.disassemble_function_with_span(movement_end, gap_end)?;
                if let Some(func) = func_opt {
                    items.push(TopLevelItem::Function(func));
                }
                if actual_end > movement_end && actual_end < gap_end {
                    let remaining = self.recover_gap_items(actual_end, gap_end)?;
                    items.extend(remaining);
                }
            }
        }

        Ok(items)
    }

    fn scan_gap_for_movements(
        &mut self,
        gap_start: usize,
        gap_end: usize,
    ) -> (Vec<TopLevelItem>, usize) {
        let mut items = Vec::new();
        let mut current_start = gap_start;

        while current_start < gap_end {
            if let Some(term_pos) = self.find_next_terminator(current_start, gap_end) {
                let movement_end = term_pos + 4;

                // Walk backward from term_pos in 4-byte steps to find the first
                // movement cell, skipping any alignment padding before the sequence.
                let action_start = {
                    let mut pos = term_pos;
                    loop {
                        if pos < current_start + 4 {
                            break;
                        }
                        let prev = pos - 4;
                        let opcode = u16::from_le_bytes([self.bytes[prev], self.bytes[prev + 1]]);
                        if self.db.get_movement_by_id(opcode).is_none()
                            || opcode == END_MOVEMENT_OPCODE
                        {
                            break;
                        }
                        pos = prev;
                    }
                    pos
                };

                // Bytes ahead of the sequence that are not padding are code nothing jumps to; stop here so
                // the caller decodes them instead of dropping them.
                let lead = action_start.saturating_sub(current_start);
                let is_padding = lead < 4
                    && self.bytes[current_start..action_start]
                        .iter()
                        .all(|&b| b == 0);
                if lead > 0 && !is_padding {
                    break;
                }

                if action_start <= term_pos {
                    self.action_offsets.insert(action_start);

                    if !self.symbols.contains_key(&action_start) {
                        let id = self.action_counter;
                        self.action_counter += 1;
                        self.symbols.insert(
                            action_start,
                            LabelInfo {
                                kind: LabelKind::Action { id },
                                name: format!("action_{}", id),
                            },
                        );
                    }

                    if let Some(action) = self.disassemble_action(action_start, movement_end) {
                        items.push(TopLevelItem::Action(action));
                    }
                }

                current_start = movement_end;
            } else {
                break;
            }
        }

        (items, current_start)
    }

    fn find_next_terminator(&self, start: usize, end: usize) -> Option<usize> {
        const END_MOVEMENT_PATTERN: [u8; 4] = [0xFE, 0x00, 0x00, 0x00];

        if start >= end || start + 4 > self.bytes.len() {
            return None;
        }

        // Movement cells are 4 bytes (2-byte opcode + 2-byte param), so EndMovement is
        // always at a 4-byte stride from the movement start. Movements can begin at either
        // 4-byte or 4-byte+2-byte-aligned positions, so we search both stride phases and
        // return the earliest match.
        let search_end = end.min(self.bytes.len().saturating_sub(3));
        let aligned = if start.is_multiple_of(2) {
            start
        } else {
            start + 1
        };
        let mut earliest: Option<usize> = None;
        for base in [aligned, aligned + 2] {
            for pos in (base..search_end).step_by(4) {
                if self.bytes[pos..pos + 4] == END_MOVEMENT_PATTERN {
                    if earliest.is_none_or(|e| pos < e) {
                        earliest = Some(pos);
                    }
                    break;
                }
            }
        }
        earliest
    }

    #[allow(clippy::too_many_lines)] // movement-blob detection adds lines; splitting would obscure the single-pass decode logic
    fn disassemble_function_with_span(
        &self,
        start: usize,
        end: usize,
    ) -> DecompileResult<(Option<IrFunction>, usize)> {
        let mut instructions: Vec<IrOpcode> = Vec::new();
        let mut pc = start;

        let headers = if let Some(info) = self.symbols.get(&start) {
            match &info.kind {
                LabelKind::Script { slot_ids } => {
                    let base_name = format!("script_{}", slot_ids[0] + 1);
                    slot_ids
                        .iter()
                        .map(|&slot_id| FunctionHeader {
                            name: base_name.clone(),
                            id: Some(slot_id),
                            is_public: true,
                        })
                        .collect()
                }
                LabelKind::Internal => vec![FunctionHeader {
                    name: info.name.clone(),
                    id: None,
                    is_public: false,
                }],
                LabelKind::Action { .. } => return Ok((None, start)),
            }
        } else {
            vec![FunctionHeader {
                name: format!("label_{:04X}", start),
                id: None,
                is_public: false,
            }]
        };

        while pc < end {
            if let Some(info) = self.symbols.get(&pc)
                && pc != start
            {
                instructions.push(IrOpcode::Label(info.name.clone()));
            }

            if pc + 2 > end || pc + 2 > self.bytes.len() {
                break;
            }

            let opcode = u16::from_le_bytes([self.bytes[pc], self.bytes[pc + 1]]);

            if let Some((name, cmd)) = self.db.get_script_cmd_by_id(opcode) {
                let (args, bytes_consumed) = self.decode_command_args(pc, cmd, name)?;

                let is_hard_terminator = Self::is_hard_terminator_name(name);
                let is_soft_terminator = Self::is_soft_terminator_name(name);

                instructions.push(IrOpcode::Command {
                    name: name.clone(),
                    args,
                });

                pc += 2 + bytes_consumed;

                if is_hard_terminator && !self.symbols.contains_key(&pc) {
                    break;
                }

                if is_soft_terminator && self.should_stop_at_return(pc, end) {
                    break;
                }
            } else {
                break;
            }
        }

        if instructions.is_empty() {
            return Ok((None, pc));
        }

        Ok((
            Some(IrFunction {
                headers,
                instructions,
            }),
            pc,
        ))
    }

    #[allow(dead_code)]
    fn disassemble_function(
        &self,
        start: usize,
        end: usize,
    ) -> DecompileResult<Option<IrFunction>> {
        self.disassemble_function_with_span(start, end)
            .map(|(f, _)| f)
    }

    /// Decode a movement list in `start..end` without reading beyond the list.
    ///
    /// Return its IR and first unread offset, allowing a final terminator halfword.
    fn disassemble_action_with_span(&self, start: usize, end: usize) -> (Option<IrAction>, usize) {
        let mut instructions: Vec<IrOpcode> = Vec::new();
        let mut pc = start;

        let name = self
            .symbols
            .get(&start)
            .map_or_else(|| format!("action_{:04X}", start), |info| info.name.clone());

        let end = end.min(self.bytes.len());
        while pc + 2 <= end {
            let opcode = u16::from_le_bytes([self.bytes[pc], self.bytes[pc + 1]]);
            let param = if opcode == END_MOVEMENT_OPCODE {
                0
            } else {
                if pc + 4 > end {
                    break;
                }
                u16::from_le_bytes([self.bytes[pc + 2], self.bytes[pc + 3]])
            };

            if let Some((mov_name, _)) = self.db.get_movement_by_id(opcode) {
                let args = if opcode == END_MOVEMENT_OPCODE {
                    vec![]
                } else {
                    vec![Arg::Value(i32::from(param))]
                };

                instructions.push(IrOpcode::Command {
                    name: mov_name.clone(),
                    args,
                });

                pc += if opcode == END_MOVEMENT_OPCODE {
                    (end - pc).min(4)
                } else {
                    4
                };

                if opcode == END_MOVEMENT_OPCODE {
                    break;
                }
            } else {
                instructions.push(IrOpcode::Command {
                    name: format!("Movement_0x{:02X}", opcode),
                    args: vec![Arg::Value(i32::from(param))],
                });
                pc += 4;
            }
        }

        if instructions.is_empty() {
            return (None, pc);
        }

        (Some(IrAction { name, instructions }), pc)
    }

    #[allow(dead_code)]
    fn disassemble_action(&self, start: usize, end: usize) -> Option<IrAction> {
        self.disassemble_action_with_span(start, end).0
    }

    fn decode_command_args(
        &self,
        opcode_pc: usize,
        cmd: &Command,
        cmd_name: &str,
    ) -> DecompileResult<(Vec<Arg>, usize)> {
        let params = self.get_variant_params_at(opcode_pc + 2, cmd);

        let mut binary_args: Vec<Arg> = Vec::new();
        let mut offset = opcode_pc + 2;

        for param in params {
            let size = param.param_type.size();

            if offset + size > self.bytes.len() {
                break;
            }

            let value = match size {
                1 => i32::from(self.bytes[offset]),
                2 => i32::from(u16::from_le_bytes([
                    self.bytes[offset],
                    self.bytes[offset + 1],
                ])),
                4 => {
                    if param.name == "relative_jump" {
                        let rel = i32::from_le_bytes([
                            self.bytes[offset],
                            self.bytes[offset + 1],
                            self.bytes[offset + 2],
                            self.bytes[offset + 3],
                        ]);
                        let target = (offset as i32 + rel + 4) as usize;
                        let target_is_action = self.action_offsets.contains(&target);
                        let target_is_script_boundary = if target + 2 <= self.bytes.len() {
                            let target_opcode =
                                u16::from_le_bytes([self.bytes[target], self.bytes[target + 1]]);
                            self.db.get_script_cmd_by_id(target_opcode).is_some()
                        } else {
                            false
                        };

                        if let Some(info) = self.symbols.get(&target)
                            && (target_is_action || target_is_script_boundary)
                        {
                            binary_args.push(Arg::Pointer(info.name.clone()));
                        } else {
                            let opcode_word = if opcode_pc + 2 <= self.bytes.len() {
                                u16::from_le_bytes([
                                    self.bytes[opcode_pc],
                                    self.bytes[opcode_pc + 1],
                                ])
                            } else {
                                0
                            };
                            let bin_len = self.bytes.len();
                            let ctx_lo = offset.saturating_sub(8);
                            let ctx_hi = (offset + 12).min(bin_len);
                            let snippet = if ctx_lo < ctx_hi {
                                self.bytes[ctx_lo..ctx_hi]
                                    .iter()
                                    .map(|b| format!("{b:02x}"))
                                    .collect::<Vec<_>>()
                                    .join(" ")
                            } else {
                                String::new()
                            };
                            let cmd_id =
                                cmd.id.map(|id| format!(" cmd_id={id}")).unwrap_or_default();
                            return Err(DecompileError::InvalidFormat {
                                message: format!(
                                    "Unresolved relative_jump while decoding '{}'{} @ opcode offset {:#x} \
(opcode u16 {:#06x}; operand @ {:#x}; {} bytes): rel {}; target {:#x}; in_bounds={}; sym={}; act={}; cmd_bd={}; \
If target >> file size, variant/param layout likely does not match this binary + DatabaseV2.\n\
snippet [{}..{}]: {}",
                                    cmd_name,
                                    cmd_id,
                                    opcode_pc,
                                    opcode_word,
                                    offset,
                                    bin_len,
                                    rel,
                                    target,
                                    target < bin_len,
                                    self.symbols.contains_key(&target),
                                    target_is_action,
                                    target_is_script_boundary,
                                    ctx_lo,
                                    ctx_hi,
                                    snippet,
                                ),
                            });
                        }
                        offset += size;
                        continue;
                    }
                    i32::from_le_bytes([
                        self.bytes[offset],
                        self.bytes[offset + 1],
                        self.bytes[offset + 2],
                        self.bytes[offset + 3],
                    ])
                }
                _ => 0,
            };

            binary_args.push(Arg::Value(value));
            offset += size;
        }

        let bytes_consumed = offset - (opcode_pc + 2);
        let final_args = Self::omit_trailing_defaults(&binary_args, params);
        Ok((final_args, bytes_consumed))
    }

    fn get_variant_params_at<'b>(
        &'b self,
        start: usize,
        cmd: &'b Command,
    ) -> &'b [crate::database::ParamDef] {
        if cmd.variants.is_some() && start + 2 <= self.bytes.len() {
            let mode = u16::from_le_bytes([self.bytes[start], self.bytes[start + 1]]) as u8;
            let variant_params = cmd.get_variant_params(mode);
            if !variant_params.is_empty() {
                return variant_params;
            }
        }
        &cmd.params
    }

    fn omit_trailing_defaults(
        binary_args: &[Arg],
        params: &[crate::database::ParamDef],
    ) -> Vec<Arg> {
        if binary_args.is_empty() {
            return Vec::new();
        }

        let mut trailing_defaults = 0;
        for i in (0..binary_args.len()).rev() {
            if i >= params.len() {
                break;
            }
            let param = &params[i];
            let arg = &binary_args[i];

            let matches_default = if is_autovar_param(param) {
                false
            } else if let Some(default_str) = &param.default {
                if let Arg::Value(v) = arg {
                    if let Some(default_val) = Self::parse_default_value(default_str) {
                        *v == default_val
                    } else {
                        false
                    }
                } else {
                    false
                }
            } else {
                false
            };

            if matches_default {
                trailing_defaults += 1;
            } else {
                break;
            }
        }

        let keep_count = binary_args.len() - trailing_defaults;
        binary_args[..keep_count].to_vec()
    }

    fn parse_default_value(default_str: &str) -> Option<i32> {
        let s = default_str.trim();
        if s == "TRUE" || s == "true" {
            Some(1)
        } else if s == "FALSE" || s == "false" {
            Some(0)
        } else if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
            i32::from_str_radix(hex, 16).ok()
        } else {
            s.parse::<i32>().ok()
        }
    }

    fn command_size(cmd: &Command) -> usize {
        cmd.params.iter().map(|p| p.param_type.size()).sum()
    }

    fn command_size_at(&self, pc: usize, cmd: &Command) -> usize {
        if cmd.variants.is_some() && pc + 4 <= self.bytes.len() {
            let mode = u16::from_le_bytes([self.bytes[pc + 2], self.bytes[pc + 3]]) as u8;
            let variant_params = cmd.get_variant_params(mode);
            if !variant_params.is_empty() {
                return variant_params.iter().map(|p| p.param_type.size()).sum();
            }
        }
        Self::command_size(cmd)
    }

    fn is_jump_command(name: &str) -> bool {
        let key = normalize_command_name(name);
        key.contains("goto") || key.contains("jump") || key.starts_with("call")
    }

    fn is_action_reference(name: &str) -> bool {
        matches!(
            normalize_command_name(name).as_str(),
            "applymovement" | "applymovementex" | "lockformovement"
        )
    }

    fn is_hard_terminator_name(name: &str) -> bool {
        name.eq_ignore_ascii_case("end")
    }

    fn is_soft_terminator_name(name: &str) -> bool {
        name.eq_ignore_ascii_case("return")
    }

    fn extract_jump_target(&self, pc: usize, cmd: &Command) -> Option<usize> {
        let mut offset = pc + 2;
        let params = self.get_variant_params_at(offset, cmd);

        for param in params {
            let size = param.param_type.size();

            if param.name == "relative_jump" && offset + 4 <= self.bytes.len() {
                let rel = i32::from_le_bytes([
                    self.bytes[offset],
                    self.bytes[offset + 1],
                    self.bytes[offset + 2],
                    self.bytes[offset + 3],
                ]);
                return Some((offset as i32 + rel + 4) as usize);
            }

            offset += size;
        }

        None
    }

    fn extract_action_offset(&self, pc: usize, cmd: &Command) -> Option<usize> {
        let mut offset = pc + 2;
        let params = self.get_variant_params_at(offset, cmd);

        for param in params {
            let size = param.param_type.size();

            if param.name == "relative_jump" && offset + 4 <= self.bytes.len() {
                let rel = i32::from_le_bytes([
                    self.bytes[offset],
                    self.bytes[offset + 1],
                    self.bytes[offset + 2],
                    self.bytes[offset + 3],
                ]);
                return Some((offset as i32 + rel + 4) as usize);
            }

            offset += size;
        }

        None
    }

    fn should_stop_at_return(&self, pc: usize, end: usize) -> bool {
        let next_action = self
            .action_offsets
            .iter()
            .filter(|&&off| off > pc && off <= end)
            .min();

        if let Some(&action_off) = next_action {
            let has_code_between = self.symbols.iter().any(|(&off, info)| {
                off > pc && off < action_off && !matches!(info.kind, LabelKind::Action { .. })
            });
            !has_code_between
        } else {
            let has_code_label_ahead = self.symbols.iter().any(|(&off, info)| {
                off >= pc && off < end && !matches!(info.kind, LabelKind::Action { .. })
            });
            if has_code_label_ahead {
                return false;
            }
            let aligned_pc = if pc.is_multiple_of(2) { pc } else { pc + 1 };
            self.has_movement_sequence_at(aligned_pc, end)
        }
    }

    fn has_movement_sequence_at(&self, start: usize, end: usize) -> bool {
        if start + 4 > self.bytes.len() || start >= end {
            return false;
        }

        let scan_limit = end.min(self.bytes.len());
        let mut pos = start;
        let mut count = 0;

        while pos + 4 <= scan_limit {
            let opcode = u16::from_le_bytes([self.bytes[pos], self.bytes[pos + 1]]);

            if opcode == END_MOVEMENT_OPCODE {
                return count > 0;
            }

            if self.db.get_movement_by_id(opcode).is_none() {
                return false;
            }

            count += 1;
            pos += 4;
        }

        false
    }
}

pub fn disassemble_bytes(db: &DatabaseV2, bytes: Vec<u8>) -> DecompileResult<ScriptOutput> {
    let mut disasm = Disassembler::new(db, bytes);
    disasm.disassemble()
}

#[cfg(test)]
mod opcode_collision_tests {
    use crate::compiler::ir::{IrOpcode, TopLevelItem};
    use crate::database::DatabaseV2;
    use crate::decompiler::{ScriptOutput, disassemble_bytes};

    fn assert_no_goto_and_has_action(items: &[TopLevelItem]) {
        assert!(
            items.iter().any(|t| matches!(t, TopLevelItem::Action(_))),
            "expected a movement Action; got {items:#?}",
        );
        assert!(
            !items.iter().any(|t| matches!(
                t,
                TopLevelItem::Function(f) if f.instructions.iter().any(|op| matches!(
                    op,
                    IrOpcode::Command { name, .. } if name == "GoTo"
                )),
            )),
            "GoTo script cmd must not be emitted where movement id 22 is intended",
        );
    }

    /// Movement immediately after the script End, no padding between them.
    #[test]
    fn movement_id_22_is_not_decoded_as_goto_no_padding() {
        let mut bin = Vec::new();
        // rel=2, abs=6 → script at code_start
        bin.extend_from_slice(&[0x02, 0x00, 0x00, 0x00]);
        bin.extend_from_slice(&super::JUMP_TABLE_END_MARKER); // code_start=6
        bin.extend_from_slice(&[0x02, 0x00]); // End at 6-7
        bin.extend_from_slice(&[0x16, 0x00, 0x01, 0x00]); // WalkFasterWest at 8-11
        bin.extend_from_slice(&[0xFE, 0x00, 0x00, 0x00]); // EndMovement at 12-15

        let db = DatabaseV2::test_platinum();
        let ScriptOutput::Normal { items, .. } = disassemble_bytes(db, bin).expect("disassemble")
        else {
            panic!("expected normal script output");
        };
        assert_no_goto_and_has_action(&items);
    }

    /// Movement preceded by 2 bytes of alignment padding in the gap.  Opcode 22
    /// (`WalkFasterWest`) is also a valid script `GoTo` id, so the disassembler
    /// must not try to decode it as a script command in this context.
    #[test]
    fn movement_id_22_is_not_decoded_as_goto_with_alignment_padding() {
        let mut bin = Vec::new();
        // rel=2, abs=6 → script at code_start
        bin.extend_from_slice(&[0x02, 0x00, 0x00, 0x00]);
        bin.extend_from_slice(&super::JUMP_TABLE_END_MARKER); // code_start=6
        bin.extend_from_slice(&[0x02, 0x00]); // End at 6-7
        bin.extend_from_slice(&[0x00, 0x00]); // 2-byte alignment padding at 8-9
        bin.extend_from_slice(&[0x16, 0x00, 0x01, 0x00]); // WalkFasterWest at 10-13
        bin.extend_from_slice(&[0xFE, 0x00, 0x00, 0x00]); // EndMovement at 14-17

        let db = DatabaseV2::test_platinum();
        let ScriptOutput::Normal { items, .. } = disassemble_bytes(db, bin).expect("disassemble")
        else {
            panic!("expected normal script output");
        };
        assert_no_goto_and_has_action(&items);
    }

    /// Check adjacent referenced lists with two-byte terminators and a count of 254.
    #[test]
    fn halfword_movement_terminators_do_not_consume_the_next_action() {
        let bin = [
            &[2, 0, 0, 0, 0x13, 0xFD][..],   // Script at 6
            &[0x5E, 0, 255, 0, 10, 0, 0, 0], // ApplyMovement -> 24
            &[0x5E, 0, 255, 0, 8, 0, 0, 0],  // ApplyMovement -> 30
            &[2, 0],                         // End
            &[0x20, 0, 1, 0, 0xFE, 0],       // WalkOnSpotNormalNorth + EndMovement
            &[0, 0, 0xFE, 0, 0xFE, 0],       // FaceNorth(254) + EndMovement
        ]
        .concat();
        let db = DatabaseV2::test_platinum();
        let output = disassemble_bytes(db, bin).expect("disassemble");
        let ScriptOutput::Normal { items, .. } = &output else {
            panic!("expected normal script output");
        };
        assert_no_goto_and_has_action(items);
        for item in items {
            if let TopLevelItem::Action(action) = item {
                assert!(
                    matches!(action.instructions.last(), Some(IrOpcode::Command { name, .. }) if name == "EndMovement"),
                    "movement terminator was lost: {action:#?}"
                );
            }
        }
        assert_eq!(
            items
                .iter()
                .filter(|item| matches!(item, TopLevelItem::Action(_)))
                .count(),
            2
        );
        let source =
            crate::decompiler::ir_to_source(&output, crate::DecompileContext::standalone(db, None));
        assert!(!source.contains("BufferContestantMonName"), "{source}");
        crate::compile(
            &source,
            db,
            &crate::ConstantDb::new(),
            crate::BinaryQuirk::default(),
        )
        .unwrap_or_else(|error| panic!("{error}\n{source}"));
    }

    #[test]
    fn rejects_files_too_small_for_any_script() {
        let db = DatabaseV2::test_platinum();
        let err = disassemble_bytes(db, vec![0, 0, 0]).unwrap_err();

        assert_eq!(
            err.to_string(),
            "Invalid binary format: File too small to contain a valid script"
        );
    }

    #[test]
    fn detects_empty_levelscript_binary() {
        let db = DatabaseV2::test_platinum();
        let output = disassemble_bytes(db, vec![0, 0, 0, 0]).expect("disassemble");

        let ScriptOutput::Levelscript(levelscript) = output else {
            panic!("expected levelscript output");
        };
        assert!(levelscript.is_empty());
    }

    #[test]
    fn preserves_multiple_jump_table_end_markers() {
        let mut bin = Vec::new();
        bin.extend_from_slice(&[0x04, 0x00, 0x00, 0x00]); // rel=4, abs=8
        bin.extend_from_slice(&super::JUMP_TABLE_END_MARKER);
        bin.extend_from_slice(&super::JUMP_TABLE_END_MARKER);
        bin.extend_from_slice(&[0x02, 0x00]); // End

        let db = DatabaseV2::test_platinum();
        let ScriptOutput::Normal {
            items,
            jump_table_end_marker_count,
        } = disassemble_bytes(db, bin).expect("disassemble")
        else {
            panic!("expected normal script output");
        };

        assert_eq!(jump_table_end_marker_count, 2);
        assert!(matches!(items.as_slice(), [TopLevelItem::Function(_)]));
    }

    #[test]
    fn resolves_relative_jump_targets_to_internal_labels() {
        let mut bin = Vec::new();
        bin.extend_from_slice(&[0x02, 0x00, 0x00, 0x00]); // rel=2, abs=6
        bin.extend_from_slice(&super::JUMP_TABLE_END_MARKER);
        bin.extend_from_slice(&[0x16, 0x00]); // GoTo
        bin.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]); // target = operand + 4 = 12
        bin.extend_from_slice(&[0x02, 0x00]); // End at 12

        let db = DatabaseV2::test_platinum();
        let ScriptOutput::Normal { items, .. } = disassemble_bytes(db, bin).expect("disassemble")
        else {
            panic!("expected normal script output");
        };

        let TopLevelItem::Function(function) = &items[0] else {
            panic!("expected function");
        };
        assert!(function.instructions.iter().any(|op| matches!(
            op,
            IrOpcode::Command { name, args }
                if name == "GoTo" && matches!(args.as_slice(), [crate::compiler::ir::Arg::Pointer(label)] if label == "label_000C")
        )));
        assert!(items.iter().any(|item| matches!(
            item,
            TopLevelItem::Function(function)
                if function.headers[0].name == "label_000C" && !function.headers[0].is_public
        )));
    }
}
