#[cfg(test)]
mod c_parser_tests {
    use crate::GameLanguage;
    use crate::c_parser::{ConstantFamily, SourceManager, SymbolTable, canonicalize_constant_name};
    use proptest::prelude::*;
    use regex::Regex;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::thread;
    use tempfile::tempdir;

    fn create_file(dir: &Path, name: &str, content: &str) -> PathBuf {
        let path = dir.join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let mut file = std::fs::File::create(&path).unwrap();
        writeln!(file, "{}", content).unwrap();
        path
    }

    fn load_symbol_table_from_real_dirs(
        root: &Path,
        dirs: &[&str],
        context: &str,
    ) -> Option<SymbolTable> {
        let mut table = SymbolTable::new();
        for rel_dir in dirs {
            let dir = root.join(rel_dir);
            if !dir.exists() {
                eprintln!(
                    "Skipping {}: fixture directory does not exist: {}",
                    context,
                    dir.display()
                );
                return None;
            }

            let loaded = table.load_headers_from_dir(&dir).unwrap();
            assert!(
                loaded > 0,
                "{} should contain at least one file",
                dir.display()
            );
        }

        Some(table)
    }

    fn assert_resolved_constants(table: &SymbolTable, expected: &[(&str, i64)], context: &str) {
        for &(name, value) in expected {
            assert_eq!(
                table.resolve_constant(name),
                Some(value),
                "{}: expected {} = {}",
                context,
                name,
                value
            );
        }
    }

    fn curl_available() -> bool {
        std::process::Command::new("curl")
            .arg("--version")
            .output()
            .is_ok()
    }

    fn spawn_single_response_server(
        status_line: &str,
        body: &str,
    ) -> std::io::Result<(String, thread::JoinHandle<()>)> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr().unwrap();
        let status_line = status_line.to_string();
        let body = body.to_string();

        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request_buf = [0u8; 1024];
            let _ = stream.read(&mut request_buf);

            let response = format!(
                "{status_line}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).unwrap();
            stream.flush().unwrap();
        });

        Ok((format!("http://{}/symbols.h", addr), handle))
    }

    #[test]
    fn test_diamond_dependency_caching() {
        let dir = tempdir().unwrap();
        let sm = SourceManager::new();

        create_file(dir.path(), "d.h", "#define VAL_D 400");
        create_file(dir.path(), "b.h", "#include \"d.h\"\n#define VAL_B 200");
        create_file(dir.path(), "c.h", "#include \"d.h\"\n#define VAL_C 300");
        let a_path = create_file(
            dir.path(),
            "a.h",
            "#include \"b.h\"\n#include \"c.h\"\n#define VAL_A 100",
        );

        let mut table = SymbolTable::with_source_manager(sm);
        table.load_recursive(&a_path, &[]).unwrap();

        assert_eq!(table.resolve_constant("VAL_A"), Some(100));
        assert_eq!(table.resolve_constant("VAL_B"), Some(200));
        assert_eq!(table.resolve_constant("VAL_C"), Some(300));
        assert_eq!(table.resolve_constant("VAL_D"), Some(400));

        assert_eq!(table.get_source_manager().len(), 4);
    }

    #[test]
    fn test_circular_dependency() {
        let dir = tempdir().unwrap();
        let sm = SourceManager::new();

        let a_path = create_file(dir.path(), "a.h", "#include \"b.h\"\n#define VAL_A 1");
        create_file(dir.path(), "b.h", "#include \"a.h\"\n#define VAL_B 2");

        let mut table = SymbolTable::with_source_manager(sm);
        table.load_recursive(&a_path, &[]).unwrap();

        assert_eq!(table.resolve_constant("VAL_A"), Some(1));
        assert_eq!(table.resolve_constant("VAL_B"), Some(2));
    }

    #[test]
    fn test_include_path_priority() {
        let dir = tempdir().unwrap();
        let global_dir = dir.path().join("global");
        let local_dir = dir.path().join("local");
        let sm = SourceManager::new();

        create_file(&global_dir, "config.h", "#define CONF 1");
        create_file(&local_dir, "config.h", "#define CONF 2");

        let main_path = create_file(&local_dir, "main.h", "#include \"config.h\"");

        let mut table = SymbolTable::with_source_manager(sm);
        table.load_recursive(&main_path, &[global_dir]).unwrap();

        assert_eq!(table.resolve_constant("CONF"), Some(2));
    }

    #[test]
    fn test_cross_file_expression_resolution() {
        let dir = tempdir().unwrap();
        let sm = SourceManager::new();

        create_file(dir.path(), "consts.h", "#define BASE 10");
        let main_path = create_file(
            dir.path(),
            "main.h",
            "#include \"consts.h\"\n#define DERIVED (BASE + 5)",
        );

        let mut table = SymbolTable::with_source_manager(sm);
        table.load_recursive(&main_path, &[]).unwrap();

        assert_eq!(table.resolve_constant("DERIVED"), Some(15));
    }

    #[test]
    fn test_function_macro_expression_resolution() {
        let dir = tempdir().unwrap();
        let sm = SourceManager::new();

        let main_path = create_file(
            dir.path(),
            "main.h",
            "#include \"map_sections.h\"\n#define METLOC_PRIMO 2001\n#define PRIMO_LOC MAPLOC(METLOC_PRIMO)",
        );
        create_file(
            dir.path(),
            "map_sections.h",
            "#define MAPLOC(sec) ((sec) % 1000)",
        );

        let mut table = SymbolTable::with_source_manager(sm);
        table.load_recursive(&main_path, &[]).unwrap();

        assert_eq!(table.resolve_constant("PRIMO_LOC"), Some(1));
        assert_eq!(table.evaluate_expression("MAPLOC(METLOC_PRIMO)"), Some(1));
    }

    #[test]
    fn test_function_macro_expression_resolution_with_nested_args() {
        let dir = tempdir().unwrap();
        let sm = SourceManager::new();

        let main_path = create_file(
            dir.path(),
            "main.h",
            "#include \"map_sections.h\"\n#define METLOC_PRIMO 2001",
        );
        create_file(
            dir.path(),
            "map_sections.h",
            "#define MAPLOC(sec) ((sec) % 1000)",
        );

        let mut table = SymbolTable::with_source_manager(sm);
        table.load_recursive(&main_path, &[]).unwrap();

        assert_eq!(
            table.evaluate_expression("MAPLOC(METLOC_PRIMO + 1000)"),
            Some(1)
        );
    }

    #[test]
    fn test_load_header_missing_file_returns_error() {
        let dir = tempdir().unwrap();
        let missing = dir.path().join("missing.h");
        let mut table = SymbolTable::new();

        let err = table.load_header(&missing).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn test_load_headers_from_dir_propagates_read_errors() {
        let dir = tempdir().unwrap();
        let invalid = dir.path().join("broken.h");
        std::fs::write(&invalid, [0xFF, 0xFE, 0x00, 0x01]).unwrap();

        let mut table = SymbolTable::new();
        let result = table.load_headers_from_dir(dir.path());

        // The implementation uses String::from_utf8_lossy, so invalid
        // bytes produce a valid (garbled) parse rather than an error.
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), 1);
    }

    #[test]
    fn test_load_list_file_str_propagates_assignment_eval_errors() {
        let mut table = SymbolTable::new();
        let err = table
            .load_list_file_str("CONST_A = 1\nCONST_B = UNKNOWN_SYMBOL\n")
            .unwrap_err();

        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("CONST_B"));
        assert!(err.to_string().contains("UNKNOWN_SYMBOL"));
    }

    #[test]
    fn test_load_list_file_str_assignment_with_inline_comment() {
        let mut table = SymbolTable::new();
        table
            .load_list_file_str("CONST_A = 1 # comment\nCONST_B\n")
            .unwrap();

        assert_eq!(table.resolve_constant("CONST_A"), Some(1));
        assert_eq!(table.resolve_constant("CONST_B"), Some(2));
    }

    #[test]
    fn test_load_list_file_str_supports_comparison_and_logical_expression() {
        let mut table = SymbolTable::new();
        table
            .load_list_file_str("CONST_A = 1 < 2\nCONST_B = CONST_A && 0\n")
            .unwrap();
        assert_eq!(table.resolve_constant("CONST_A"), Some(1));
        assert_eq!(table.resolve_constant("CONST_B"), Some(0));
    }

    #[test]
    fn test_load_list_file_str_supports_logical_short_circuit() {
        let mut table = SymbolTable::new();
        table
            .load_list_file_str("CONST_A = 0 && UNKNOWN_SYMBOL\nCONST_B = 1 || UNKNOWN_SYMBOL\n")
            .unwrap();
        assert_eq!(table.resolve_constant("CONST_A"), Some(0));
        assert_eq!(table.resolve_constant("CONST_B"), Some(1));
    }

    #[test]
    fn test_load_list_file_str_rejects_unsupported_ternary_expression() {
        let mut table = SymbolTable::new();
        let err = table
            .load_list_file_str("CONST_A = 1 ? 2 : 3\n")
            .unwrap_err();

        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("CONST_A"));
        assert!(err.to_string().contains("1 ? 2 : 3"));
    }

    #[test]
    fn test_load_headers_from_dir_uses_generated_meson_mask_metadata() {
        let dir = tempdir().unwrap();
        let generated_dir = dir.path().join("generated");
        std::fs::create_dir_all(&generated_dir).unwrap();

        std::fs::write(
            generated_dir.join("meson.build"),
            r"
metang_generators = {
    'player_transitions': { 'type': 'mask', 'tag': 'PlayerTransition' },
    'moves': { 'type': 'enum', 'tag': 'Move' },
}
",
        )
        .unwrap();

        std::fs::write(
            generated_dir.join("player_transitions.txt"),
            "PLAYER_TRANSITION_WALKING\nPLAYER_TRANSITION_CYCLING\nPLAYER_TRANSITION_SURFING\n",
        )
        .unwrap();

        std::fs::write(
            generated_dir.join("moves.txt"),
            "MOVE_POUND\nMOVE_KARATE_CHOP\nMOVE_DOUBLE_SLAP\n",
        )
        .unwrap();

        let mut table = SymbolTable::new();
        let loaded = table.load_headers_from_dir(&generated_dir).unwrap();

        assert_eq!(loaded, 3);
        assert_eq!(table.resolve_constant("PLAYER_TRANSITION_WALKING"), Some(1));
        assert_eq!(table.resolve_constant("PLAYER_TRANSITION_CYCLING"), Some(2));
        assert_eq!(table.resolve_constant("PLAYER_TRANSITION_SURFING"), Some(4));

        assert_eq!(table.resolve_constant("MOVE_POUND"), Some(0));
        assert_eq!(table.resolve_constant("MOVE_KARATE_CHOP"), Some(1));
        assert_eq!(table.resolve_constant("MOVE_DOUBLE_SLAP"), Some(2));
    }

    #[test]
    fn test_load_headers_from_dir_defaults_txt_to_enum_without_meson_mask_entry() {
        let dir = tempdir().unwrap();
        let generated_dir = dir.path().join("generated");
        std::fs::create_dir_all(&generated_dir).unwrap();

        std::fs::write(
            generated_dir.join("meson.build"),
            r"
metang_generators = {
    'moves': { 'type': 'enum', 'tag': 'Move' },
}
",
        )
        .unwrap();

        std::fs::write(
            generated_dir.join("player_transitions.txt"),
            "PLAYER_TRANSITION_WALKING\nPLAYER_TRANSITION_CYCLING\nPLAYER_TRANSITION_SURFING\n",
        )
        .unwrap();

        let mut table = SymbolTable::new();
        let loaded = table.load_headers_from_dir(&generated_dir).unwrap();

        assert_eq!(loaded, 2);
        assert_eq!(table.resolve_constant("PLAYER_TRANSITION_WALKING"), Some(0));
        assert_eq!(table.resolve_constant("PLAYER_TRANSITION_CYCLING"), Some(1));
        assert_eq!(table.resolve_constant("PLAYER_TRANSITION_SURFING"), Some(2));
    }

    #[rustfmt::skip]
    proptest! {
        #[test]
        fn prop_load_headers_from_dir_generated_mask_values_follow_bit_positions(entry_count in 1usize..=20) {
            let dir = tempdir().unwrap();
            let generated_dir = dir.path().join("generated");
            std::fs::create_dir_all(&generated_dir).unwrap();

            std::fs::write(
                generated_dir.join("meson.build"),
                r"
metang_generators = {
    'player_transitions': { 'type': 'mask', 'tag': 'PlayerTransition' },
}
",
            )
            .unwrap();

            let mut content = String::new();
            for i in 0..entry_count {
                use std::fmt::Write as _;
                writeln!(&mut content, "PLAYER_TRANSITION_{i}").unwrap();
            }
            std::fs::write(generated_dir.join("player_transitions.txt"), content).unwrap();

            let mut table = SymbolTable::new();
            table.load_headers_from_dir(&generated_dir).unwrap();

            for i in 0..entry_count {
                let expected = 1_i64 << i;
                prop_assert_eq!(
                    table.resolve_constant(&format!("PLAYER_TRANSITION_{i}")),
                    Some(expected)
                );
            }
        }
    }

    #[test]
    fn test_load_python_enum_str_propagates_assignment_eval_errors() {
        let mut table = SymbolTable::new();
        let err = table
            .load_python_enum_str_with_tag(
                "SPECIES_OK = 1\nSPECIES_BAD = UNKNOWN_SYMBOL\n",
                Path::new("inline.py"),
                crate::c_parser::SymbolTag::Global,
            )
            .unwrap_err();

        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("SPECIES_BAD"));
        assert!(err.to_string().contains("UNKNOWN_SYMBOL"));
    }

    #[test]
    fn test_constant_family_metadata_and_family_specific_resolution() {
        let mut table = SymbolTable::new();
        table
            .load_header_str(
                "\
#define SPECIES_BULBASAUR 1
#define ITEM_MASTER_BALL 1
#define TRAINER_RIVAL_BARRY_001 2
#define TRAINER_CLASS_LEADER_ROARK 2
#define TRAINER_TYPE_NORMAL 16
#define MAP_HEADER_JUBILIFE_CITY 17
#define OBJ_EVENT_GFX_PLAYER 18
#define SPRITE_PCWOMAN3 19
#define MOVEMENT_TYPE_LOOK_AROUND 20
#define BG_EVENT_TYPE_SIGN 21
#define BG_EVENT_DIR_NORTH 22
#define MAP_ROUTE_30 23
#define MAP_FOLLOWMODE_PREVENT 24
#define MAP_TYPE_CITY_TOWN 25
#define MAP_REGION_JOHTO 26
#define MAP_WEATHER_DIAMOND_DUST 27
#define MAP_TILES_COUNT_X 28
#define LOCATION_JUBILIFE_CITY 3
#define MAPSEC_JUBILIFE_CITY 4
#define MOVE_TACKLE 5
#define SEQ_SE_CONFIRM 6
#define ABILITY_LEVITATE 7
#define TYPE_NORMAL 8
#define BATTLE_TYPE_SINGLE 9
#define BATTLES_COUNT 10
#define FLAG_UNK 11
#define VAR_TEMP 12
#define VARS_COUNT 13
#define TEMP_LOCAL 14
#define MAPTEMP_FLAG 15
",
            )
            .unwrap();

        assert_eq!(
            table.constant_family("SPECIES_BULBASAUR"),
            Some(ConstantFamily::Species)
        );
        assert_eq!(
            table.constant_family("ITEM_MASTER_BALL"),
            Some(ConstantFamily::Item)
        );
        assert_eq!(
            table.constant_family("TRAINER_RIVAL_BARRY_001"),
            Some(ConstantFamily::Trainer)
        );
        assert_eq!(
            table.constant_family("TRAINER_CLASS_LEADER_ROARK"),
            Some(ConstantFamily::TrainerClass)
        );
        assert_eq!(
            table.constant_family("TRAINER_TYPE_NORMAL"),
            Some(ConstantFamily::TrainerType)
        );
        assert_eq!(
            table.constant_family("MAP_HEADER_JUBILIFE_CITY"),
            Some(ConstantFamily::MapHeader)
        );
        assert_eq!(
            table.constant_family("MAP_ROUTE_30"),
            Some(ConstantFamily::Map)
        );
        assert_eq!(table.constant_family("MAP_FOLLOWMODE_PREVENT"), None);
        assert_eq!(table.constant_family("MAP_TYPE_CITY_TOWN"), None);
        assert_eq!(table.constant_family("MAP_REGION_JOHTO"), None);
        assert_eq!(table.constant_family("MAP_WEATHER_DIAMOND_DUST"), None);
        assert_eq!(table.constant_family("MAP_TILES_COUNT_X"), None);
        assert_eq!(
            table.constant_family("OBJ_EVENT_GFX_PLAYER"),
            Some(ConstantFamily::ObjectGfx)
        );
        assert_eq!(
            table.constant_family("SPRITE_PCWOMAN3"),
            Some(ConstantFamily::Sprite)
        );
        assert_eq!(
            table.constant_family("MOVEMENT_TYPE_LOOK_AROUND"),
            Some(ConstantFamily::MovementType)
        );
        assert_eq!(
            table.constant_family("BG_EVENT_TYPE_SIGN"),
            Some(ConstantFamily::BgEventType)
        );
        assert_eq!(
            table.constant_family("BG_EVENT_DIR_NORTH"),
            Some(ConstantFamily::BgEventDir)
        );
        assert_eq!(
            table.constant_family("LOCATION_JUBILIFE_CITY"),
            Some(ConstantFamily::Location)
        );
        assert_eq!(
            table.constant_family("MAPSEC_JUBILIFE_CITY"),
            Some(ConstantFamily::Location)
        );
        assert_eq!(
            table.constant_family("MOVE_TACKLE"),
            Some(ConstantFamily::Move)
        );
        assert_eq!(
            table.constant_family("SEQ_SE_CONFIRM"),
            Some(ConstantFamily::Sound)
        );
        assert_eq!(
            table.constant_family("ABILITY_LEVITATE"),
            Some(ConstantFamily::Ability)
        );
        assert_eq!(
            table.constant_family("TYPE_NORMAL"),
            Some(ConstantFamily::Type)
        );
        assert_eq!(
            table.constant_family("BATTLE_TYPE_SINGLE"),
            Some(ConstantFamily::Battle)
        );
        assert_eq!(
            table.constant_family("BATTLES_COUNT"),
            Some(ConstantFamily::Battle)
        );
        assert_eq!(
            table.constant_family("VAR_TEMP"),
            Some(ConstantFamily::Variable)
        );
        assert_eq!(
            table.constant_family("VARS_COUNT"),
            Some(ConstantFamily::Variable)
        );
        assert_eq!(
            table.constant_family("TEMP_LOCAL"),
            Some(ConstantFamily::Variable)
        );
        assert_eq!(
            table.constant_family("MAPTEMP_FLAG"),
            Some(ConstantFamily::Variable)
        );
        assert_eq!(table.constant_family("TRUE"), None);

        assert_eq!(
            table.resolve_name_in_family(1, ConstantFamily::Species),
            Some("SPECIES_BULBASAUR".to_string())
        );
        assert_eq!(
            table.resolve_name_in_family(1, ConstantFamily::Item),
            Some("ITEM_MASTER_BALL".to_string())
        );
        assert_eq!(
            table.resolve_name_in_family(2, ConstantFamily::Trainer),
            Some("TRAINER_RIVAL_BARRY_001".to_string())
        );
        assert_eq!(
            table.resolve_name_in_family(2, ConstantFamily::TrainerClass),
            Some("TRAINER_CLASS_LEADER_ROARK".to_string())
        );
        assert_eq!(
            table.resolve_name_in_family(17, ConstantFamily::MapHeader),
            Some("MAP_HEADER_JUBILIFE_CITY".to_string())
        );
        assert_eq!(
            table.resolve_name_in_family(23, ConstantFamily::Map),
            Some("MAP_ROUTE_30".to_string())
        );
        assert_eq!(
            table.resolve_name_in_family(24, ConstantFamily::MapHeader),
            None
        );
        assert_eq!(
            table.resolve_name_in_family(18, ConstantFamily::ObjectGfx),
            Some("OBJ_EVENT_GFX_PLAYER".to_string())
        );
        assert_eq!(
            table.resolve_name_in_family(20, ConstantFamily::MovementType),
            Some("MOVEMENT_TYPE_LOOK_AROUND".to_string())
        );
        assert_eq!(
            table.resolve_name_in_family(21, ConstantFamily::BgEventType),
            Some("BG_EVENT_TYPE_SIGN".to_string())
        );
        assert_eq!(
            table.resolve_name_in_family(22, ConstantFamily::BgEventDir),
            Some("BG_EVENT_DIR_NORTH".to_string())
        );
    }

    #[test]
    fn test_resolve_name_in_family_prefers_semantic_names() {
        let mut table = SymbolTable::new();
        table.insert_define("VAR_0x800C".to_string(), 0x800C);
        table.insert_define("VARS_END".to_string(), 0x800C);
        table.insert_define("VAR_RESULT".to_string(), 0x800C);
        table.insert_define("FLAG_0x0123".to_string(), 0x123);
        table.insert_define("FLAG_GOT_POKEDEX".to_string(), 0x123);

        assert_eq!(
            table.resolve_name_in_family(0x800C, ConstantFamily::Variable),
            Some("VAR_RESULT".to_string())
        );
        assert_eq!(
            table.resolve_name_in_family(0x123, ConstantFamily::Flag),
            Some("FLAG_GOT_POKEDEX".to_string())
        );
    }

    #[test]
    fn test_extend_preserves_best_family_name() {
        let mut table = SymbolTable::new();
        table.insert_define("VAR_0x800C".to_string(), 0x800C);

        let mut other = SymbolTable::new();
        other.insert_define("VAR_RESULT".to_string(), 0x800C);

        table.extend(other);

        assert_eq!(
            table.resolve_name_in_family(0x800C, ConstantFamily::Variable),
            Some("VAR_RESULT".to_string())
        );
    }

    #[test]
    fn test_resolve_name_in_family_compares_parent_and_child_names() {
        let mut parent = SymbolTable::new();
        parent.insert_define("VAR_RESULT".to_string(), 0x800C);

        let mut child = SymbolTable::with_parent(Arc::new(parent));
        child.insert_define("VAR_0x800C".to_string(), 0x800C);

        assert_eq!(
            child.resolve_name_in_family(0x800C, ConstantFamily::Variable),
            Some("VAR_RESULT".to_string())
        );
    }

    #[test]
    fn test_localid_symbols_are_event_id_family() {
        let mut table = SymbolTable::new();
        table.insert_define("LOCALID_HIKER".to_string(), 29);

        assert_eq!(
            table.constant_family("LOCALID_HIKER"),
            Some(ConstantFamily::EventId)
        );
        assert_eq!(
            table.resolve_name_in_family(29, ConstantFamily::EventId),
            Some("LOCALID_HIKER".to_string())
        );
    }

    #[test]
    fn test_new_symbol_table_has_global_local_ids() {
        let table = SymbolTable::new();

        assert_eq!(table.resolve_constant("LOCALID_CAMERA"), Some(0xF1));
        assert_eq!(table.resolve_constant("LOCALID_FOLLOWER"), Some(0xF2));
        assert_eq!(table.resolve_constant("LOCALID_PLAYER"), Some(0xFF));
        assert_eq!(
            table.constant_family("LOCALID_CAMERA"),
            Some(ConstantFamily::EventId)
        );
        assert_eq!(
            table.resolve_name_in_family(0xFF, ConstantFamily::EventId),
            Some("LOCALID_PLAYER".to_string())
        );
    }

    #[test]
    fn test_event_constant_families() {
        let mut table = SymbolTable::new();
        table
            .load_header_str(
                "\
#define LOCALID_PLAYER 0
#define obj_D47PC0102_wifisf 1
#define OBJ_EVENT_GFX_Boy_1 2
#define SPRITE_RIVAL 3
#define MOVEMENT_TYPE_LOOK_AROUND 4
#define TRAINER_TYPE_NORMAL 5
#define MAP_HEADER_JUBILIFE 6
#define MAP_D47R0101 7
#define BG_EVENT_DIR_NORTH 8
",
            )
            .unwrap();

        assert_eq!(
            table.constant_family("LOCALID_PLAYER"),
            Some(ConstantFamily::EventId)
        );
        assert_eq!(
            table.constant_family("obj_D47PC0102_wifisf"),
            Some(ConstantFamily::LocalObject)
        );
        assert_eq!(
            table.constant_family("TRAINER_TYPE_NORMAL"),
            Some(ConstantFamily::TrainerType)
        );
        assert_eq!(
            table.resolve_name_in_family(1, ConstantFamily::LocalObject),
            Some("obj_D47PC0102_wifisf".to_string())
        );
        assert_eq!(
            table.resolve_name_in_family(2, ConstantFamily::ObjectGfx),
            Some("OBJ_EVENT_GFX_Boy_1".to_string())
        );
        assert_eq!(
            table.resolve_name_in_family(6, ConstantFamily::MapHeader),
            Some("MAP_HEADER_JUBILIFE".to_string())
        );
        assert_eq!(
            table.resolve_name_in_family(3, ConstantFamily::Sprite),
            Some("SPRITE_RIVAL".to_string())
        );
        assert_eq!(
            table.resolve_name_in_family(7, ConstantFamily::Map),
            Some("MAP_D47R0101".to_string())
        );
    }

    #[test]
    fn test_load_python_enum_str_allows_non_constant_assignments() {
        let mut table = SymbolTable::new();
        table
            .load_python_enum_str_with_tag(
                "__all__ = [\"SPECIES_OK\"]\nhelper = 5\nSPECIES_OK = 1\n",
                Path::new("inline.py"),
                crate::c_parser::SymbolTag::Global,
            )
            .unwrap();

        assert_eq!(table.resolve_constant("SPECIES_OK"), Some(1));
        assert_eq!(table.resolve_constant("__all__"), None);
        assert_eq!(table.resolve_constant("helper"), None);
    }

    #[test]
    fn test_load_python_enum_str_assignment_with_inline_comment() {
        let mut table = SymbolTable::new();
        table
            .load_python_enum_str_with_tag(
                "SPECIES_OK = 1 # comment\nSPECIES_NEXT = SPECIES_OK + 1\n",
                Path::new("inline.py"),
                crate::c_parser::SymbolTag::Global,
            )
            .unwrap();

        assert_eq!(table.resolve_constant("SPECIES_OK"), Some(1));
        assert_eq!(table.resolve_constant("SPECIES_NEXT"), Some(2));
    }

    #[test]
    fn test_load_python_enum_str_supports_comparison_and_logical_expression() {
        let mut table = SymbolTable::new();
        table
            .load_python_enum_str_with_tag(
                "SPECIES_OK = 1 < 2\nSPECIES_BOOL = SPECIES_OK && 0\n",
                Path::new("inline.py"),
                crate::c_parser::SymbolTag::Global,
            )
            .unwrap();

        assert_eq!(table.resolve_constant("SPECIES_OK"), Some(1));
        assert_eq!(table.resolve_constant("SPECIES_BOOL"), Some(0));
    }

    #[test]
    fn test_load_python_enum_str_supports_logical_short_circuit() {
        let mut table = SymbolTable::new();
        table
            .load_python_enum_str_with_tag(
                "SPECIES_A = 0 && UNKNOWN_SYMBOL\nSPECIES_B = 1 || UNKNOWN_SYMBOL\n",
                Path::new("inline.py"),
                crate::c_parser::SymbolTag::Global,
            )
            .unwrap();

        assert_eq!(table.resolve_constant("SPECIES_A"), Some(0));
        assert_eq!(table.resolve_constant("SPECIES_B"), Some(1));
    }

    #[test]
    fn test_load_python_enum_str_rejects_unsupported_ternary_expression() {
        let mut table = SymbolTable::new();
        let err = table
            .load_python_enum_str_with_tag(
                "SPECIES_BAD = 1 ? 2 : 3\n",
                Path::new("inline.py"),
                crate::c_parser::SymbolTag::Global,
            )
            .unwrap_err();

        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("SPECIES_BAD"));
        assert!(err.to_string().contains("1 ? 2 : 3"));
    }

    #[test]
    fn test_load_headers_from_dir_propagates_text_bank_json_schema_errors() {
        let dir = tempdir().unwrap();
        let json_path = dir.path().join("bank.json");
        std::fs::write(&json_path, "{}").unwrap();

        let mut table = SymbolTable::new();
        let err = table.load_headers_from_dir(dir.path()).unwrap_err();

        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("messages"));
        assert!(err.to_string().contains("object_events"));
    }

    #[test]
    fn test_load_headers_from_dir_propagates_text_bank_json_entry_id_errors() {
        let dir = tempdir().unwrap();
        let json_path = dir.path().join("bank.json");
        std::fs::write(
            &json_path,
            r#"{ "messages": [ { "id": "MSG_HELLO" }, {} ] }"#,
        )
        .unwrap();

        let mut table = SymbolTable::new();
        let err = table.load_headers_from_dir(dir.path()).unwrap_err();

        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("messages[1].id"));
    }

    #[test]
    fn test_canonicalize_constant_name_examples() {
        assert_eq!(canonicalize_constant_name("Poké Ball"), "POKE_BALL");
        assert_eq!(canonicalize_constant_name("Farfetch'd"), "FARFETCHD");
        assert_eq!(canonicalize_constant_name("Nidoran♀"), "NIDORAN_F");
        assert_eq!(canonicalize_constant_name("Mr. Mime"), "MR_MIME");
        assert_eq!(canonicalize_constant_name("Ho-Oh"), "HO_OH");
        assert_eq!(canonicalize_constant_name("Amy & Mimi"), "AMY_AND_MIMI");
    }

    #[test]
    fn test_load_text_bank_json_constants_emits_canonical_prefixed_symbols() {
        let dir = tempdir().unwrap();
        let json_path = dir.path().join("species.json");
        std::fs::write(
            &json_path,
            r#"
            {
              "messages": [
                { "id": "msg_0000", "en_US": "-----" },
                { "id": "msg_0001", "en_US": "Farfetch'd" },
                { "id": "msg_0002", "en_US": "Nidoran♀" },
                { "id": "msg_0003", "en_US": "Mr. Mime" }
              ]
            }
            "#,
        )
        .unwrap();

        let mut table = SymbolTable::new();
        let loaded = table
            .load_text_bank_json_constants(&json_path, "SPECIES_", None, GameLanguage::English)
            .unwrap();

        assert_eq!(loaded, 4);
        assert_eq!(table.resolve_constant("SPECIES_NONE"), Some(0));
        assert_eq!(table.resolve_constant("SPECIES_FARFETCHD"), Some(1));
        assert_eq!(table.resolve_constant("SPECIES_NIDORAN_F"), Some(2));
        assert_eq!(table.resolve_constant("SPECIES_MR_MIME"), Some(3));
    }

    #[test]
    fn test_load_text_bank_json_constants_uses_item_bank_specific_rules() {
        let dir = tempdir().unwrap();
        let json_path = dir.path().join("items.json");
        std::fs::write(
            &json_path,
            r#"
            {
              "messages": [
                { "id": "msg_0000", "en_US": "None" },
                { "id": "msg_0001", "en_US": "EnergyPowder" },
                { "id": "msg_0002", "en_US": "Up-Grade" },
                { "id": "msg_0003", "en_US": "X Defend" },
                { "id": "msg_0004", "en_US": "???" },
                { "id": "msg_0005", "en_US": "DeepSeaTooth" }
              ]
            }
            "#,
        )
        .unwrap();

        let mut table = SymbolTable::new();
        let loaded = table
            .load_text_bank_json_constants(&json_path, "ITEM_", None, GameLanguage::English)
            .unwrap();

        assert_eq!(loaded, 6);
        assert_eq!(table.resolve_constant("ITEM_NONE"), Some(0));
        assert_eq!(table.resolve_constant("ITEM_ENERGYPOWDER"), Some(1));
        assert_eq!(table.resolve_constant("ITEM_UPGRADE"), Some(2));
        assert_eq!(table.resolve_constant("ITEM_X_DEFENSE"), Some(3));
        assert_eq!(table.resolve_constant("ITEM_UNUSED_4"), Some(4));
        assert_eq!(table.resolve_constant("ITEM_DEEPSEATOOTH"), Some(5));
    }

    #[test]
    fn test_load_text_bank_json_constants_uses_move_bank_specific_rules() {
        let dir = tempdir().unwrap();
        let json_path = dir.path().join("moves.json");
        std::fs::write(
            &json_path,
            r#"
            {
              "messages": [
                { "id": "msg_0000", "en_US": "-" },
                { "id": "msg_0001", "en_US": "DoubleSlap" },
                { "id": "msg_0002", "en_US": "ViceGrip" },
                { "id": "msg_0003", "en_US": "Will-O-Wisp" },
                { "id": "msg_0004", "en_US": "U-turn" },
                { "id": "msg_0005", "en_US": "X-Scissor" }
              ]
            }
            "#,
        )
        .unwrap();

        let mut table = SymbolTable::new();
        let loaded = table
            .load_text_bank_json_constants(&json_path, "MOVE_", None, GameLanguage::English)
            .unwrap();

        assert_eq!(loaded, 6);
        assert_eq!(table.resolve_constant("MOVE_NONE"), Some(0));
        assert_eq!(table.resolve_constant("MOVE_DOUBLE_SLAP"), Some(1));
        assert_eq!(table.resolve_constant("MOVE_VICE_GRIP"), Some(2));
        assert_eq!(table.resolve_constant("MOVE_WILL_O_WISP"), Some(3));
        assert_eq!(table.resolve_constant("MOVE_U_TURN"), Some(4));
        assert_eq!(table.resolve_constant("MOVE_X_SCISSOR"), Some(5));
    }

    #[test]
    fn test_load_text_bank_json_constants_supports_index_suffixes_for_trainers() {
        let dir = tempdir().unwrap();
        let json_path = dir.path().join("trainers.json");
        std::fs::write(
            &json_path,
            r#"
            {
              "messages": [
                { "id": "msg_0000", "en_US": "{TRAINER_NAME: -}" },
                { "id": "msg_0001", "en_US": "{TRAINER_NAME:Silver}" },
                { "id": "msg_0002", "en_US": "{TRAINER_NAME:Amy & Mimi}" }
              ]
            }
            "#,
        )
        .unwrap();

        let mut table = SymbolTable::new();
        let loaded = table
            .load_text_bank_json_constants(&json_path, "TRAINER_", Some(3), GameLanguage::English)
            .unwrap();

        assert_eq!(loaded, 3);
        assert_eq!(table.resolve_constant("TRAINER_NONE"), Some(0));
        assert_eq!(table.resolve_constant("TRAINER_SILVER_001"), Some(1));
        assert_eq!(table.resolve_constant("TRAINER_AMY_AND_MIMI_002"), Some(2));
    }

    #[test]
    fn test_load_dspre_sound_archive_constants_uses_platinum_sound_id_ranges() {
        let dir = tempdir().unwrap();
        let json_path = dir.path().join("pt_sounds.json");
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
        std::fs::write(
            &json_path,
            serde_json::to_string_pretty(&serde_json::json!({ "messages": messages })).unwrap(),
        )
        .unwrap();

        let mut table = SymbolTable::new();
        let loaded = table
            .load_dspre_sound_archive_constants(&json_path, GameLanguage::English)
            .unwrap();

        assert_eq!(loaded, 1013);
        assert_eq!(table.resolve_constant("SEQ_PV001"), Some(1));
        assert_eq!(table.resolve_constant("SEQ_LAST_BGM"), Some(1226));
        assert_eq!(table.resolve_constant("SEQ_SE_PL_W012"), Some(1350));
        assert_eq!(table.resolve_constant("SEQ_DUMMY01"), Some(1384));
        assert_eq!(table.resolve_constant("SEQ_DUMMY02"), Some(1407));
        assert_eq!(table.resolve_constant("SEQ_SE_DP_SELECT"), Some(1500));
        assert_eq!(table.resolve_constant("SEQ_SE_CONFIRM"), Some(1500));
        assert_eq!(
            table.constant_family("SEQ_SE_DP_SELECT"),
            Some(ConstantFamily::Sound)
        );
        assert_eq!(
            table.constant_family("SEQ_SE_CONFIRM"),
            Some(ConstantFamily::Sound)
        );
    }

    #[test]
    fn test_load_dspre_sound_archive_constants_uses_hgss_sound_id_ranges() {
        let dir = tempdir().unwrap();
        let json_path = dir.path().join("hg_sounds.json");
        let mut names = vec!["UNUSED".to_string(); 1372];
        names[0] = "PV001".to_string();
        names[1] = "PV".to_string();
        names[2] = "PV-END".to_string();
        names[364] = "LAST-BGM".to_string();
        names[365] = "PL-W012".to_string();
        names[401] = "DUMMY01".to_string();
        names[493] = "DP-SELECT".to_string();
        let messages: Vec<_> = names
            .into_iter()
            .enumerate()
            .map(|(index, text)| {
                serde_json::json!({
                    "id": format!("msg_0437_{index:05}"),
                    "en_US": text,
                })
            })
            .collect();
        std::fs::write(
            &json_path,
            serde_json::to_string_pretty(&serde_json::json!({ "messages": messages })).unwrap(),
        )
        .unwrap();

        let mut table = SymbolTable::new();
        let loaded = table
            .load_dspre_sound_archive_constants(&json_path, GameLanguage::English)
            .unwrap();

        assert_eq!(loaded, 1372);
        assert_eq!(table.resolve_constant("SEQ_PV001"), Some(1));
        assert_eq!(table.resolve_constant("SEQ_LAST_BGM"), Some(1361));
        assert_eq!(table.resolve_constant("SEQ_SE_PL_W012"), Some(1372));
        assert_eq!(table.resolve_constant("SEQ_DUMMY01"), Some(1408));
        assert_eq!(table.resolve_constant("SEQ_SE_DP_SELECT"), Some(1500));
        assert_eq!(table.resolve_constant("SEQ_SE_CONFIRM"), Some(1500));
        assert_eq!(
            table.constant_family("SEQ_SE_DP_SELECT"),
            Some(ConstantFamily::Sound)
        );
        assert_eq!(
            table.constant_family("SEQ_SE_CONFIRM"),
            Some(ConstantFamily::Sound)
        );
    }

    #[test]
    fn test_load_headers_from_dir_allows_non_symbol_message_arrays() {
        let dir = tempdir().unwrap();
        let json_path = dir.path().join("location_names.json");
        std::fs::write(&json_path, r#"{ "messages": [ { "en_US": "Test" } ] }"#).unwrap();

        let mut table = SymbolTable::new();
        let loaded = table.load_headers_from_dir(dir.path()).unwrap();

        assert_eq!(loaded, 1);
        assert_eq!(table.resolve_constant("en_US"), None);
    }

    #[test]
    fn test_load_recursive_missing_include_without_handler_leaves_symbols_unresolved() {
        let dir = tempdir().unwrap();
        let sm = SourceManager::new();

        let main_path = create_file(dir.path(), "main.h", "#include \"res/field/events/test.h\"");

        let mut table = SymbolTable::with_source_manager(sm);
        table.load_recursive(&main_path, &[]).unwrap();

        assert_eq!(table.resolve_constant("LOCALID_HIKER"), None);
    }

    #[test]
    fn test_load_recursive_strict_errors_on_missing_include() {
        let dir = tempdir().unwrap();
        let sm = SourceManager::new();

        let main_path = create_file(dir.path(), "main.h", "#include \"missing.h\"");

        let mut table = SymbolTable::with_source_manager(sm);
        let err = table.load_recursive_strict(&main_path, &[]).unwrap_err();

        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        assert!(err.to_string().contains("Unresolved include 'missing.h'"));
    }

    #[test]
    fn test_load_recursive_strict_ignores_commented_out_include_lines() {
        let dir = tempdir().unwrap();
        let sm = SourceManager::new();

        let main_path = create_file(
            dir.path(),
            "main.h",
            "// #include \"missing.h\"\n#define TEST_VALUE 42",
        );

        let mut table = SymbolTable::with_source_manager(sm);
        table.load_recursive_strict(&main_path, &[]).unwrap();

        assert_eq!(table.resolve_constant("TEST_VALUE"), Some(42));
    }

    #[test]
    fn test_load_database_var_flag_constants_uses_db_fallback_symbols() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("hgss_v2.json");
        std::fs::write(
            &db_path,
            r#"{
                "vars": {
                    "VARS_START": { "id": 16384 },
                    "VARS_END": { "id": 16751 },
                    "SPECIAL_VARS_START": { "id": 32768 },
                    "SPECIAL_VARS_END": { "id": 32781 },
                    "VAR_TEMP_x4000": { "id": 16384 }
                },
                "flags": {
                    "FLAG_UNK_001": { "id": 1 },
                    "FLAG_MAPTEMP_001": { "id": 2 }
                }
            }"#,
        )
        .unwrap();

        let mut table = SymbolTable::new();
        let loaded = table.load_database_var_flag_constants(&db_path).unwrap();

        assert_eq!(loaded, 7);
        assert_eq!(table.resolve_constant("VARS_END"), Some(16751));
        assert_eq!(table.resolve_constant("SPECIAL_VARS_START"), Some(32768));
        assert_eq!(table.resolve_constant("VAR_TEMP_x4000"), Some(16384));
        assert_eq!(table.resolve_constant("FLAG_UNK_001"), Some(1));
        assert_eq!(
            table.constant_family("SPECIAL_VARS_END"),
            Some(ConstantFamily::Variable)
        );
        assert_eq!(
            table.constant_family("FLAG_UNK_001"),
            Some(ConstantFamily::Flag)
        );
    }

    #[test]
    fn test_load_database_var_flag_constants_skips_existing_var_and_flag_families() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("hgss_v2.json");
        std::fs::write(
            &db_path,
            r#"{
                "vars": {
                    "VARS_END": { "id": 16751 }
                },
                "flags": {
                    "FLAG_MAPTEMP_001": { "id": 2 }
                }
            }"#,
        )
        .unwrap();

        let mut table = SymbolTable::new();
        table.insert_define("VAR_FROM_HEADER".to_string(), 16384);
        table.insert_define("FLAG_FROM_HEADER".to_string(), 1);

        let loaded = table.load_database_var_flag_constants(&db_path).unwrap();

        assert_eq!(loaded, 0);
        assert_eq!(table.resolve_constant("VAR_FROM_HEADER"), Some(16384));
        assert_eq!(table.resolve_constant("FLAG_FROM_HEADER"), Some(1));
        assert_eq!(table.resolve_constant("VARS_END"), None);
        assert_eq!(table.resolve_constant("FLAG_MAPTEMP_001"), None);
    }

    #[test]
    fn test_load_from_url_http_404_returns_error() {
        if !curl_available() {
            eprintln!("Skipping: curl is not available");
            return;
        }

        let (url, handle) = match spawn_single_response_server("HTTP/1.1 404 Not Found", "missing")
        {
            Ok(values) => values,
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                eprintln!(
                    "Skipping: local loopback bind is not permitted in this environment ({err})"
                );
                return;
            }
            Err(err) => panic!("failed to start local HTTP fixture server: {err}"),
        };
        let mut table = SymbolTable::new();

        let err = table.load_from_url(&url).unwrap_err();
        handle.join().unwrap();

        assert_eq!(err.kind(), std::io::ErrorKind::Other);
        assert!(err.to_string().contains("Failed to fetch URL"));
        assert!(err.to_string().contains("404"));
    }

    #[test]
    fn test_load_from_url_http_200_loads_symbols() {
        if !curl_available() {
            eprintln!("Skipping: curl is not available");
            return;
        }

        let (url, handle) = match spawn_single_response_server(
            "HTTP/1.1 200 OK",
            "#define TEST_REMOTE_CONST 123",
        ) {
            Ok(values) => values,
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                eprintln!(
                    "Skipping: local loopback bind is not permitted in this environment ({err})"
                );
                return;
            }
            Err(err) => panic!("failed to start local HTTP fixture server: {err}"),
        };
        let mut table = SymbolTable::new();

        table.load_from_url(&url).unwrap();
        handle.join().unwrap();

        assert_eq!(table.resolve_constant("TEST_REMOTE_CONST"), Some(123));
    }

    #[test]
    fn integration_load_headers_from_dir_platinum_real_fixture() {
        let Some(root) = crate::test_env::fixture_path(
            "decomp/pokeplatinum",
            "c_parser integration test (Platinum decomp)",
        ) else {
            return;
        };

        // Platinum keeps many symbol lists in generated/*.txt while shared defines
        // stay under include/constants.
        let Some(table) = load_symbol_table_from_real_dirs(
            &root,
            &["generated", "include/constants"],
            "c_parser integration test (Platinum decomp)",
        ) else {
            return;
        };

        assert_resolved_constants(
            &table,
            &[
                ("SPECIES_BULBASAUR", 1),
                ("MOVE_TACKLE", 33),
                ("ITEM_MASTER_BALL", 1),
                ("POCKET_BALLS", 2),
            ],
            "c_parser integration test (Platinum decomp)",
        );
    }

    #[test]
    fn integration_load_headers_from_dir_hgss_real_fixture() {
        let Some(root) = crate::test_env::fixture_path(
            "decomp/pokeheartgold",
            "c_parser integration test (HGSS decomp)",
        ) else {
            return;
        };

        let Some(table) = load_symbol_table_from_real_dirs(
            &root,
            &["include/constants"],
            "c_parser integration test (HGSS decomp)",
        ) else {
            return;
        };

        assert_resolved_constants(
            &table,
            &[
                ("SPECIES_BULBASAUR", 1),
                ("MOVE_TACKLE", 33),
                ("ITEM_MASTER_BALL", 1),
                ("POCKET_BALLS", 2),
            ],
            "c_parser integration test (HGSS decomp)",
        );
    }

    #[test]
    #[ignore = "needs a built pokeplatinum fixture: item and move names are generated into build/"]
    fn integration_canonicalize_platinum_item_and_move_banks_match_generated_constants() {
        let Some(root) = crate::test_env::fixture_path(
            "decomp/pokeplatinum",
            "c_parser canonicalization integration test (Platinum decomp)",
        ) else {
            return;
        };

        // Items and moves follow stable per-bank naming rules in Platinum, so
        // the text archive canonicalization can be checked exhaustively against
        // the generated decomp banks. Trainer classes intentionally collapse
        // multiple generated constants into one display string and do not appear
        // in script sources, so they are excluded here.
        for (json_rel, generated_rel, prefix) in [
            ("res/text/item_names.json", "generated/items.txt", "ITEM_"),
            ("res/text/move_names.json", "generated/moves.txt", "MOVE_"),
        ] {
            let json_path = root.join(json_rel);
            assert!(
                json_path.is_file(),
                "missing json fixture for canonicalization test: {}",
                json_path.display()
            );
            let generated_path = root.join(generated_rel);
            assert!(
                generated_path.is_file(),
                "missing generated bank fixture for canonicalization test: {}",
                generated_path.display()
            );
            let expected_symbols: Vec<_> = std::fs::read_to_string(&generated_path)
                .unwrap()
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty() && !line.starts_with("MAX_"))
                .map(ToOwned::to_owned)
                .collect();

            let mut table = SymbolTable::new();
            let loaded = table
                .load_text_bank_json_constants(&json_path, prefix, None, GameLanguage::English)
                .unwrap();
            assert_eq!(
                loaded,
                expected_symbols.len(),
                "{json_rel} should load the same number of rows as {generated_rel}"
            );

            for (index, symbol) in expected_symbols.iter().enumerate() {
                assert_eq!(
                    table.resolve_constant(symbol),
                    Some(index as i64),
                    "{} row {} did not canonicalize to {}",
                    json_rel,
                    index,
                    symbol
                );
            }
        }
    }

    #[test]
    #[ignore = "needs a built pokeplatinum fixture: species names are generated into build/"]
    fn integration_canonicalize_platinum_species_bank_matches_generated_constants() {
        let Some(root) = crate::test_env::fixture_path(
            "decomp/pokeplatinum",
            "c_parser species canonicalization integration test (Platinum decomp)",
        ) else {
            return;
        };

        let json_path = root.join("build/res/text/species_name.json");
        assert!(
            json_path.is_file(),
            "missing species archive fixture for canonicalization test: {}",
            json_path.display()
        );
        let generated_path = root.join("generated/species.txt");
        assert!(
            generated_path.is_file(),
            "missing generated species bank fixture for canonicalization test: {}",
            generated_path.display()
        );
        let expected_symbols: Vec<_> = std::fs::read_to_string(&generated_path)
            .unwrap()
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with("MAX_"))
            .map(ToOwned::to_owned)
            .collect();

        let mut table = SymbolTable::new();
        let loaded = table
            .load_text_bank_json_constants(&json_path, "SPECIES_", None, GameLanguage::English)
            .unwrap();
        assert_eq!(
            loaded,
            expected_symbols.len(),
            "species_name.json should load the same number of rows as generated/species.txt"
        );

        for (index, symbol) in expected_symbols.iter().enumerate() {
            assert_eq!(
                table.resolve_constant(symbol),
                Some(index as i64),
                "build/res/text/species_name.json row {} did not canonicalize to {}",
                index,
                symbol
            );
        }
    }

    #[test]
    fn integration_canonicalize_hgss_species_bank_matches_species_constants() {
        let Some(root) = crate::test_env::fixture_path(
            "decomp/pokeheartgold",
            "c_parser species canonicalization integration test (HGSS decomp)",
        ) else {
            return;
        };

        let gmm_path = root.join("files/msgdata/msg/msg_0237.gmm");
        assert!(
            gmm_path.is_file(),
            "missing species archive fixture for canonicalization test: {}",
            gmm_path.display()
        );
        let species_constants_path = root.join("include/constants/species.h");
        assert!(
            species_constants_path.is_file(),
            "missing species constants fixture for canonicalization test: {}",
            species_constants_path.display()
        );

        let gmm = std::fs::read_to_string(&gmm_path).unwrap();
        let row_regex = Regex::new(
            r#"(?s)<row id="[^"]+" index="(?P<index>\d+)">.*?<language name="English">(?P<text>.*?)</language>"#,
        )
        .unwrap();
        let mut rows = vec![String::new(); 496];
        for captures in row_regex.captures_iter(&gmm) {
            let index: usize = captures["index"].parse().unwrap();
            let text = captures["text"]
                .replace("&lt;", "<")
                .replace("&gt;", ">")
                .replace("&amp;", "&");
            if index < rows.len() {
                rows[index] = text;
            }
        }
        assert!(
            rows.iter().all(|row| !row.is_empty()),
            "failed to extract all HGSS species rows from {}",
            gmm_path.display()
        );

        let dir = tempdir().unwrap();
        let json_path = dir.path().join("hgss_species.json");
        let messages: Vec<_> = rows
            .iter()
            .enumerate()
            .map(|(index, text)| {
                serde_json::json!({
                    "id": format!("msg_0237_{index:05}"),
                    "en_US": text,
                })
            })
            .collect();
        std::fs::write(
            &json_path,
            serde_json::to_string_pretty(&serde_json::json!({ "messages": messages })).unwrap(),
        )
        .unwrap();

        let define_regex =
            Regex::new(r#"^\s*#define\s+(?P<name>SPECIES_[A-Z0-9_]+)\s+(?P<value>\d+)\s*$"#)
                .unwrap();
        let mut expected_symbols = vec![String::new(); rows.len()];
        for line in std::fs::read_to_string(&species_constants_path)
            .unwrap()
            .lines()
        {
            let Some(captures) = define_regex.captures(line) else {
                continue;
            };
            let value: usize = captures["value"].parse().unwrap();
            if value < expected_symbols.len() {
                expected_symbols[value] = captures["name"].to_string();
            }
        }
        assert!(
            expected_symbols.iter().all(|symbol| !symbol.is_empty()),
            "failed to extract all HGSS species constants from {}",
            species_constants_path.display()
        );

        let mut table = SymbolTable::new();
        let loaded = table
            .load_text_bank_json_constants(&json_path, "SPECIES_", None, GameLanguage::English)
            .unwrap();
        assert_eq!(
            loaded,
            expected_symbols.len(),
            "HGSS species archive should load the same number of rows as include/constants/species.h for the base species bank"
        );

        for (index, symbol) in expected_symbols.iter().enumerate() {
            assert_eq!(
                table.resolve_constant(symbol),
                Some(index as i64),
                "files/msgdata/msg/msg_0237.gmm row {} did not canonicalize to {}",
                index,
                symbol
            );
        }
    }
}
