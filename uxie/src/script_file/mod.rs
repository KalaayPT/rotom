//! Script file handling for Gen 4 Pokémon games.
//!
//! This module provides functionality for working with script files, including:
//!
//! - **Script ID Resolution**: Resolve script IDs to their containing files and associated data
//! - **Global Script Table**: Map global script IDs to script files
//!
//! ## Script ID System
//!
//! The game picks a script file and a text archive from the script ID alone
//! (`ScriptContext_LoadAndOffsetID` in pokeplatinum, `LoadScriptsAndMessagesByMapId`
//! in pokeheartgold):
//!
//! - **Global Scripts** (2000 and up): [`GlobalScriptTable`] maps each ID range to
//!   a script file and a text archive. The range start is the file's first script.
//! - **Local Scripts** (1 to 1999): the current map's script file and text archive,
//!   taken from its map header. ID 1 is the file's first script.
//!
//! A map header names a script file, a level script file and a text archive. A
//! level script only lists script IDs to run when the map loads, so a local ID in
//! it still points into the map's script file, not the level script file. Several
//! maps can share one script file; lookups by script file return the first map
//! that uses it.
//!
//! # Example
//!
//! ```rust,no_run
//! use uxie::script_file::{GlobalScriptTable, resolve_script_id};
//!
//! let table = GlobalScriptTable::platinum_hardcoded();
//! assert!(table.is_global_script(2500));
//! assert!(!table.is_global_script(100));
//!
//! // Look up which file contains script ID 2018
//! if let Some(entry) = table.lookup(2018) {
//!     println!("Script file: {}", entry.script_file_id);
//!     println!("Text archive: {}", entry.text_archive_id);
//! }
//! ```

pub mod global_script_table;
pub mod script_resolution;
pub mod script_table;

pub use global_script_table::{GlobalScriptEntry, GlobalScriptRange, GlobalScriptTable};
pub use script_resolution::{
    MapScriptInfo, ScriptFileInfo, ScriptResolution, find_maps_for_level_script_file,
    find_maps_for_script_file, get_common_script_info, get_script_file_info_for_map,
    resolve_level_script, resolve_level_script_by_file, resolve_script_id,
    resolve_script_id_by_file, resolve_script_id_by_level_script_file,
};
pub use script_table::ScriptTable;
