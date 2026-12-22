//! Completeness, TOML round-trip, Tree-sitter capture resolution, and registry tests.

use kova_theme::{
    AetherTheme, BuiltinTheme, PluginVariant, StatusState, StatusTokens, SyntaxLanguage,
    SyntaxTokenKind, ThemeLoadError, ThemePolarity, ThemeRegistry, ThemeRegistryError,
    WORKTREE_ID_LINE_WIDTH_PX, WorktreeSlot, WorktreeTokens, resolve_capture,
};

#[test]
fn builtin_presets_load_and_roundtrip_losslessly() {
    let dark = AetherTheme::builtin(BuiltinTheme::KovaIslandsDark);
    assert_eq!(dark.metadata.id, "kova-islands-dark");
    assert_eq!(dark.metadata.polarity, ThemePolarity::Dark);
    assert_eq!(dark.metadata.schema_version, 1);
    assert!(dark.tokens.syntax.comment.italic);
    assert!(dark.tokens.syntax.comment_doc.italic);
    assert!(dark.tokens.syntax.http_method.bold);

    let light = AetherTheme::builtin(BuiltinTheme::KovaLight);
    assert_eq!(light.metadata.id, "kova-light");
    assert_eq!(light.metadata.polarity, ThemePolarity::Light);
    assert_eq!(light.metadata.schema_version, 1);
    assert_eq!(light.tokens.gutter.run_icon.to_hex_string(), "#25813A");

    for theme in [&dark, &light] {
        let serialized = theme.to_toml_string().expect("theme must serialize");
        let reparsed = AetherTheme::from_toml_str(&serialized).expect("round-trip TOML must parse");
        assert_eq!(&reparsed, theme);
    }
}

#[test]
fn rejects_incomplete_unknown_and_invalid_toml_themes() {
    let dark_toml = BuiltinTheme::KovaIslandsDark.toml_source();

    // Missing required field (`plugins.warning.border`)
    let missing_field = dark_toml.replace("border = \"#CA8A04\"\n", "");
    assert!(matches!(
        AetherTheme::from_toml_str(&missing_field),
        Err(ThemeLoadError::Parse(_))
    ));

    // Unknown field rejected by `deny_unknown_fields`
    let unknown_field = format!("{dark_toml}\nextra_unknown = \"#FFFFFF\"\n");
    assert!(matches!(
        AetherTheme::from_toml_str(&unknown_field),
        Err(ThemeLoadError::Parse(_))
    ));

    // Malformed hex value
    let bad_hex = dark_toml.replace("#0E1014", "#ZZZZZZ");
    assert!(matches!(
        AetherTheme::from_toml_str(&bad_hex),
        Err(ThemeLoadError::Parse(_))
    ));

    // Unsupported schema_version
    let bad_schema = dark_toml.replace("schema_version = 1", "schema_version = 99");
    assert!(matches!(
        AetherTheme::from_toml_str(&bad_schema),
        Err(ThemeLoadError::UnsupportedSchemaVersion {
            found: 99,
            supported: 1
        })
    ));
}

#[test]
fn darcula_islands_tokens_match_the_product_contract() {
    let theme = AetherTheme::builtin(BuiltinTheme::KovaIslandsDark);
    let t = &theme.tokens;
    assert_eq!(WORKTREE_ID_LINE_WIDTH_PX, 2);
    let hex = |color: kova_theme::RgbaColor| color.to_hex_string();

    assert_eq!(hex(t.surfaces.canvas), "#0E1014");
    assert_eq!(hex(t.surfaces.input), "#121418");
    assert_eq!(hex(t.surfaces.editor), "#1A1C22");
    assert_eq!(hex(t.surfaces.island), "#16181D");
    assert_eq!(hex(t.surfaces.elevated), "#22252D");
    assert_eq!(hex(t.borders.island), "#252830");
    assert_eq!(hex(t.borders.strong), "#343844");
    assert_eq!(hex(t.text.primary), "#E4E6EB");
    assert_eq!(hex(t.text.secondary), "#A0A6B2");
    assert_eq!(hex(t.text.muted), "#707784");
    assert_eq!(hex(t.text.informational), "#9AA2B0");
    assert_eq!(hex(t.borders.input), "#313540");
    assert_eq!(hex(t.borders.accessible_control), "#707784");

    assert_eq!(hex(t.worktree.main), "#64748B");
    assert_eq!(hex(t.worktree.wt1), "#6366F1");
    assert_eq!(hex(t.worktree.wt2), "#14B8A6");
    assert_eq!(hex(t.worktree.wt3), "#8B5CF6");
    assert_eq!(hex(t.worktree.wt4), "#0EA5E9");

    assert_eq!(hex(t.status.blocked_staging), "#E5A00D");
    assert_eq!(hex(t.status.error_breakpoint_destruction_prod), "#E05252");
    assert_eq!(hex(t.status.ready_running_connected_add), "#3FB950");
    assert_eq!(hex(t.status.working_modified_active_tool), "#3B82F6");
    let worktree = [
        (WorktreeSlot::Main, "#64748B"),
        (WorktreeSlot::Wt1, "#6366F1"),
        (WorktreeSlot::Wt2, "#14B8A6"),
        (WorktreeSlot::Wt3, "#8B5CF6"),
        (WorktreeSlot::Wt4, "#0EA5E9"),
    ];
    for (slot, expected_color) in worktree {
        let line = t.worktree.indicator(slot);
        assert_eq!(hex(line.color), expected_color);
        assert_eq!(line.width_px, 2);
        assert_ne!(line.color, t.status.blocked_staging);
        assert_ne!(line.color, t.status.error_breakpoint_destruction_prod);
        assert_ne!(line.color, t.status.ready_running_connected_add);
        assert_ne!(line.color, t.status.working_modified_active_tool);
    }
}

#[test]
fn every_named_status_resolves_to_its_exact_product_color() {
    let states = [
        (StatusState::Blocked, "#E5A00D"),
        (StatusState::Staging, "#E5A00D"),
        (StatusState::Error, "#E05252"),
        (StatusState::Breakpoint, "#E05252"),
        (StatusState::Destructive, "#E05252"),
        (StatusState::Production, "#E05252"),
        (StatusState::Ready, "#3FB950"),
        (StatusState::Running, "#3FB950"),
        (StatusState::Connected, "#3FB950"),
        (StatusState::Add, "#3FB950"),
        (StatusState::Working, "#3B82F6"),
        (StatusState::Modified, "#3B82F6"),
        (StatusState::ActiveTool, "#3B82F6"),
    ];
    for preset in BuiltinTheme::ALL {
        let theme = AetherTheme::builtin(preset);
        for (state, expected_color) in states {
            assert_eq!(
                theme.tokens.status.color_for(state).to_hex_string(),
                expected_color,
                "incorrect semantic color for {state:?} in {}",
                theme.metadata.id
            );
        }
    }
}

#[test]
fn status_tokens_drive_error_breakpoint_and_change_markers_in_every_preset() {
    for preset in BuiltinTheme::ALL {
        let theme = AetherTheme::builtin(preset);
        let t = &theme.tokens;
        assert_eq!(
            t.editor.diagnostic_error,
            t.status.error_breakpoint_destruction_prod
        );
        assert_eq!(
            t.gutter.breakpoint,
            t.status.error_breakpoint_destruction_prod
        );
        assert_eq!(
            t.gutter.git_deleted,
            t.status.error_breakpoint_destruction_prod
        );
        assert_eq!(t.gutter.git_added, t.status.ready_running_connected_add);
        assert_eq!(t.gutter.debug_icon, t.status.working_modified_active_tool);
        assert_eq!(t.gutter.git_modified, t.status.working_modified_active_tool);
    }
}

#[test]
fn themes_without_new_optional_semantic_tables_remain_loadable() {
    let legacy_source = BuiltinTheme::KovaIslandsDark
        .toml_source()
        .replace("informational = \"#9AA2B0\"\n", "")
        .replace("accessible_control = \"#707784\"\n", "");
    let legacy = legacy_source
        .split("\n[status]")
        .next()
        .expect("theme source contains the status table");
    let parsed = AetherTheme::from_toml_str(legacy).expect("legacy theme stays compatible");
    assert_eq!(parsed.tokens.status, StatusTokens::default());
    assert_eq!(parsed.tokens.worktree, WorktreeTokens::default());
    assert_eq!(parsed.tokens.text.informational.to_hex_string(), "#9DA0A8");
    assert_eq!(
        parsed.tokens.borders.accessible_control.to_hex_string(),
        "#6F737A"
    );
}

#[test]
fn terminal_ansi_and_plugin_variants_are_complete() {
    for preset in BuiltinTheme::ALL {
        let theme = AetherTheme::builtin(preset);
        for idx in 0..=15 {
            assert!(
                theme.tokens.terminal.ansi(idx).is_some(),
                "ANSI index {idx} must resolve"
            );
        }
        assert!(theme.tokens.terminal.ansi(16).is_none());

        for variant in PluginVariant::ALL {
            let via_theme = theme.plugin_variant(variant);
            let via_map = theme.tokens.plugins.get(variant);
            assert_eq!(via_theme, via_map);
        }
    }
}

#[test]
fn tree_sitter_captures_resolve_for_java_and_kotlin() {
    let expected = [
        ("@keyword", SyntaxTokenKind::Keyword),
        ("keyword.modifier", SyntaxTokenKind::Keyword),
        ("@keyword.control", SyntaxTokenKind::KeywordControl),
        (
            "@keyword.control.conditional",
            SyntaxTokenKind::KeywordControl,
        ),
        ("@type", SyntaxTokenKind::Type),
        ("@type.builtin", SyntaxTokenKind::TypeBuiltin),
        ("@annotation", SyntaxTokenKind::Annotation),
        ("@attribute", SyntaxTokenKind::Annotation),
        ("@function.method.call", SyntaxTokenKind::Function),
        ("@variable.parameter", SyntaxTokenKind::Parameter),
        ("@variable.member", SyntaxTokenKind::Property),
        ("@constant.builtin", SyntaxTokenKind::Constant),
        ("@string.escape", SyntaxTokenKind::StringEscape),
        ("@number.float", SyntaxTokenKind::Number),
        ("@boolean", SyntaxTokenKind::Boolean),
        ("@operator", SyntaxTokenKind::Operator),
        ("@punctuation.bracket", SyntaxTokenKind::Punctuation),
        ("@comment", SyntaxTokenKind::Comment),
        ("@comment.documentation", SyntaxTokenKind::CommentDoc),
    ];

    for lang in [SyntaxLanguage::Java, SyntaxLanguage::Kotlin] {
        for (capture, kind) in expected {
            assert_eq!(resolve_capture(lang, capture), Some(kind));
        }
    }
    assert_eq!(resolve_capture(SyntaxLanguage::Java, ""), None);
    assert_eq!(
        resolve_capture(SyntaxLanguage::Java, "@unknown.token"),
        None
    );
}

#[test]
fn tree_sitter_captures_resolve_for_http_toml_and_json() {
    assert_eq!(
        resolve_capture(SyntaxLanguage::Http, "@keyword.http.method"),
        Some(SyntaxTokenKind::HttpMethod)
    );
    assert_eq!(
        resolve_capture(SyntaxLanguage::Http, "method.http"),
        Some(SyntaxTokenKind::HttpMethod)
    );
    assert_eq!(
        resolve_capture(SyntaxLanguage::Http, "@string.special.url"),
        Some(SyntaxTokenKind::HttpUrl)
    );
    assert_eq!(
        resolve_capture(SyntaxLanguage::Http, "@property.http.header"),
        Some(SyntaxTokenKind::HttpHeader)
    );
    assert_eq!(
        resolve_capture(SyntaxLanguage::Http, "@number.http.status"),
        Some(SyntaxTokenKind::HttpStatus)
    );
    assert_eq!(
        resolve_capture(SyntaxLanguage::Http, "@comment"),
        Some(SyntaxTokenKind::Comment)
    );

    for lang in [SyntaxLanguage::Toml, SyntaxLanguage::Json] {
        for (capture, kind) in [
            ("@property", SyntaxTokenKind::Property),
            ("@label", SyntaxTokenKind::Property),
            ("@string", SyntaxTokenKind::String),
            ("@string.escape", SyntaxTokenKind::StringEscape),
            ("@number", SyntaxTokenKind::Number),
            ("@boolean", SyntaxTokenKind::Boolean),
            ("@punctuation.delimiter", SyntaxTokenKind::Punctuation),
        ] {
            assert_eq!(resolve_capture(lang, capture), Some(kind));
        }
    }
}

#[test]
fn captures_resolve_for_yaml_xml_and_groovy() {
    for (capture, kind) in [
        ("@label", SyntaxTokenKind::Property),
        ("@property", SyntaxTokenKind::Property),
        ("@string.special", SyntaxTokenKind::Constant),
        ("@string", SyntaxTokenKind::String),
        ("@string.escape", SyntaxTokenKind::StringEscape),
        ("@number", SyntaxTokenKind::Number),
        ("@boolean", SyntaxTokenKind::Boolean),
        ("@comment", SyntaxTokenKind::Comment),
        ("@attribute", SyntaxTokenKind::Annotation),
        ("@type", SyntaxTokenKind::Type),
    ] {
        assert_eq!(resolve_capture(SyntaxLanguage::Yaml, capture), Some(kind));
    }

    for (capture, kind) in [
        ("@tag", SyntaxTokenKind::Keyword),
        ("@tag.attribute", SyntaxTokenKind::Property),
        ("@tag.delimiter", SyntaxTokenKind::Punctuation),
        ("@constant.character", SyntaxTokenKind::StringEscape),
        ("@string.special.symbol", SyntaxTokenKind::StringEscape),
        ("@string", SyntaxTokenKind::String),
        ("@comment", SyntaxTokenKind::Comment),
        ("@type", SyntaxTokenKind::Type),
    ] {
        assert_eq!(resolve_capture(SyntaxLanguage::Xml, capture), Some(kind));
        assert_eq!(resolve_capture(SyntaxLanguage::Html, capture), Some(kind));
    }

    for lang in [SyntaxLanguage::JavaScript, SyntaxLanguage::TypeScript] {
        assert_eq!(
            resolve_capture(lang, "@tag"),
            Some(SyntaxTokenKind::Keyword)
        );
        assert_eq!(
            resolve_capture(lang, "@tag.attribute"),
            Some(SyntaxTokenKind::Property)
        );
        assert_eq!(
            resolve_capture(lang, "@tag.delimiter"),
            Some(SyntaxTokenKind::Punctuation)
        );
    }

    for (capture, kind) in [
        ("@keyword", SyntaxTokenKind::Keyword),
        ("@keyword.control", SyntaxTokenKind::KeywordControl),
        ("@type", SyntaxTokenKind::Type),
        ("@type.builtin", SyntaxTokenKind::TypeBuiltin),
        ("@annotation", SyntaxTokenKind::Annotation),
        ("@function.call", SyntaxTokenKind::Function),
        ("@property", SyntaxTokenKind::Property),
        ("@constant", SyntaxTokenKind::Constant),
        ("@variable.parameter", SyntaxTokenKind::Parameter),
        ("@string", SyntaxTokenKind::String),
        ("@string.escape", SyntaxTokenKind::StringEscape),
        ("@number", SyntaxTokenKind::Number),
        ("@boolean", SyntaxTokenKind::Boolean),
        ("@operator", SyntaxTokenKind::Operator),
        ("@punctuation", SyntaxTokenKind::Punctuation),
        ("@comment", SyntaxTokenKind::Comment),
        ("@comment.documentation", SyntaxTokenKind::CommentDoc),
    ] {
        assert_eq!(resolve_capture(SyntaxLanguage::Groovy, capture), Some(kind));
    }
}

#[test]
fn captures_resolve_for_sql() {
    for (capture, kind) in [
        ("@keyword", SyntaxTokenKind::Keyword),
        ("@keyword.control", SyntaxTokenKind::KeywordControl),
        ("@type.builtin", SyntaxTokenKind::TypeBuiltin),
        ("@function", SyntaxTokenKind::Function),
        ("@function.call", SyntaxTokenKind::Function),
        ("@variable", SyntaxTokenKind::Variable),
        ("@variable.parameter", SyntaxTokenKind::Parameter),
        ("@parameter", SyntaxTokenKind::Parameter),
        ("@property", SyntaxTokenKind::Property),
        ("@string", SyntaxTokenKind::String),
        ("@string.escape", SyntaxTokenKind::StringEscape),
        ("@number", SyntaxTokenKind::Number),
        ("@boolean", SyntaxTokenKind::Boolean),
        ("@operator", SyntaxTokenKind::Operator),
        ("@punctuation", SyntaxTokenKind::Punctuation),
        ("@comment", SyntaxTokenKind::Comment),
        ("@comment.documentation", SyntaxTokenKind::CommentDoc),
    ] {
        assert_eq!(resolve_capture(SyntaxLanguage::Sql, capture), Some(kind));
    }
    assert_eq!(resolve_capture(SyntaxLanguage::Sql, ""), None);
    assert_eq!(
        resolve_capture(SyntaxLanguage::Sql, "@unknown.sql.token"),
        None
    );
}

#[test]
fn registry_manages_builtin_and_custom_themes() {
    let mut registry = ThemeRegistry::new();
    assert_eq!(registry.len(), 2);
    assert!(!registry.is_empty());
    assert_eq!(registry.active_id(), "kova-islands-dark");
    assert_eq!(registry.active().metadata.name, "Kova Islands Dark");

    let switched = registry
        .set_active("kova-light")
        .expect("kova-light is registered");
    assert_eq!(switched.metadata.id, "kova-light");
    assert_eq!(registry.active_id(), "kova-light");

    assert!(matches!(
        registry.set_active("non-existent"),
        Err(ThemeRegistryError::UnknownTheme { .. })
    ));

    let custom_toml = BuiltinTheme::KovaIslandsDark
        .toml_source()
        .replace("id = \"kova-islands-dark\"", "id = \"omarchy-custom\"")
        .replace("name = \"Kova Islands Dark\"", "name = \"Omarchy Custom\"");
    let custom_id = registry
        .register_toml(&custom_toml)
        .expect("custom TOML must register");
    assert_eq!(custom_id, "omarchy-custom");
    assert_eq!(registry.len(), 3);
    assert!(registry.get("omarchy-custom").is_some());

    registry
        .set_active("omarchy-custom")
        .expect("custom theme should activate");
    assert_eq!(registry.active_arc().metadata.id, "omarchy-custom");

    // Built-in themes cannot be unregistered.
    assert!(!registry.unregister("kova-islands-dark"));
    assert!(!registry.unregister("kova-light"));

    // Unregistering the active custom theme safely falls back to kova-islands-dark.
    let fallback = registry.unregister_custom("omarchy-custom");
    assert_eq!(fallback.as_deref(), Some("kova-islands-dark"));
    assert_eq!(registry.active_id(), "kova-islands-dark");
    assert_eq!(registry.active_arc().metadata.id, "kova-islands-dark");
    assert!(registry.get("omarchy-custom").is_none());
    assert_eq!(registry.len(), 2);
}
