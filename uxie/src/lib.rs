//! rotom's data crate: project detection, constants, script tables, map headers and
//! messages for Gen 4 Pokémon games. See `README.md` for an overview.

pub mod c_parser;
pub mod error;
pub mod game;
pub mod map_header;
pub mod provider;
pub mod rom_header;
pub mod script_file;
#[doc(hidden)]
pub mod test_env;
pub mod text_bank;
pub mod workspace;

pub use c_parser::{ConstantFamily, SymbolTable, canonicalize_constant_name};
pub use error::{Result, UxieError};
pub use game::{Game, GameFamily, GameLanguage, RomIdentity};
pub use map_header::{MapHeader, MapHeaderJson};
pub use provider::{Arm9Provider, DataProvider};
pub use rom_header::RomHeader;
pub use script_file::ScriptTable;
pub use text_bank::{
    GameStrings, TextArchive, TextBankTable, decode_text_archives, encode_text_archives,
    read_gmm_file_messages, read_text_archive_bin,
};
pub use workspace::{ProjectType, Workspace};

pub fn validate_message(s: &str) -> Vec<chatot::encode::ErrorFormat> {
    chatot::encode::validate_message(None, s)
}

pub fn format_message(text: &str) -> Result<String> {
    Ok(chatot::word_wrap(
        text,
        chatot::get_default_charmap(),
        chatot::default_glyph_widths(),
        chatot::DIALOG_LINE_MAX_PX,
    )?)
}

pub fn format_line_is_too_long(text: &str) -> Result<bool> {
    Ok(chatot::line_is_too_long(
        text,
        chatot::get_default_charmap(),
        chatot::default_glyph_widths(),
        chatot::DIALOG_LINE_MAX_PX,
    )?)
}
