use super::*;
fn codec() -> Codec {
    Codec::new(crate::charset::resolve(None, None).unwrap().charset)
}
#[test]
fn active_positions_percent_and_protected_regions_are_distinct() {
    let source = b"SELECT '%s',\"%s\",`%s`,%%s,%%%s /* %s */ -- %s\n,%s".to_vec();
    let template = Template::compile(source, codec(), false, false).unwrap();
    assert_eq!(template.slots(), 2);
    let mut cursor = 0;
    let mut out = Vec::new();
    while template
        .append_until_slot(&mut cursor, &mut out, 1024)
        .unwrap()
        .is_some()
    {
        out.push(b'7');
    }
    assert_eq!(out, b"SELECT '%s',\"%s\",`%s`,%s,%7 /* %s */ -- %s\n,7");
}
#[test]
fn special_comments_reject_only_actual_binding_and_do_not_rewrite_fixed_text() {
    assert!(matches!(
        Template::compile(b"SELECT /*! %s */ 1".to_vec(), codec(), false, false),
        Err(TemplateError::CommentBinding { .. })
    ));
    assert!(Template::compile(b"SELECT /*! '%s' */ %s".to_vec(), codec(), false, false).is_ok());
    assert!(matches!(
        Template::compile(b"SELECT %(name)s".to_vec(), codec(), false, false),
        Err(TemplateError::Named { .. })
    ));
    assert!(Template::compile(b"SELECT 1%(2)".to_vec(), codec(), false, false).is_ok());
    assert_eq!(
        Template::compile(b"SELECT %s,'unfinished".to_vec(), codec(), false, false)
            .unwrap()
            .slots(),
        1
    );
}

#[test]
fn context_changes_before_later_text_directives_are_rejected() {
    for prefix in [
        "SET sql_mode='NO_BACKSLASH_ESCAPES'",
        "SET SESSION `sql_mode`=''",
        "SET @@SESSION.sql_mode=''",
        "SET @@local.`character_set_client`=latin1",
        "SET @@`sql_mode`=''",
        "SET LOCAL character_set_connection=latin1",
        "SET NAMES latin1",
        "SET CHARACTER SET latin1",
        "SET CHARSET latin1",
        "SET collation_connection=latin1_swedish_ci",
        "SET time_zone='+01:00'",
        "SET @label=CONCAT('a', 'b'), sql_mode=''",
        "SET GLOBAL net_read_timeout=30, @@sql_mode=''",
        "SET @@GLOBAL.net_read_timeout=30, sql_mode=''",
        "SET GLOBAL net_read_timeout=30, SESSION sql_mode=''",
        "/*!80000 SET sql_mode='' */",
        "/*!80000SET sql_mode='' */",
        "/*+ fixed_hint */ SET sql_mode=''",
        "SET /*!80000 SESSION */ `sql_mode`=''",
        "CALL application_routine()",
        "EXECUTE application_statement",
    ] {
        let source = format!("{prefix}; SELECT %s");
        assert!(
            Template::compile(source.clone().into_bytes(), codec(), false, false).is_err(),
            "an unconfirmed request context must not bind later values: {source}"
        );
    }
}

#[test]
fn unrelated_settings_and_values_before_a_change_keep_their_contract() {
    for source in [
        "SET @label=@@sql_mode; SELECT %s",
        "SET @sql_mode='text'; SELECT %s",
        "SET character_set_results=latin1; SELECT %s",
        "SET net_read_timeout=30; SELECT %s",
        "SET GLOBAL sql_mode=''; SELECT %s",
        "SET GLOBAL net_read_timeout=30, sql_mode=''; SELECT %s",
        "SET @@GLOBAL.sql_mode=''; SELECT %s",
        "SET PERSIST sql_mode=''; SELECT %s",
        "SET @@PERSIST_ONLY.sql_mode=''; SELECT %s",
        "SET @sql_mode=@@sql_mode, @name=CONCAT('a', 'b'); SELECT %s",
        "/*+ fixed_hint */ SELECT %s",
        "SELECT 'SET NAMES latin1;'; SELECT %s",
        "/* SET sql_mode=''; */ SELECT %s",
        "SELECT %s; SET sql_mode=''; SELECT 1",
        "SET sql_mode=%s",
    ] {
        assert_eq!(
            Template::compile(source.as_bytes().to_vec(), codec(), false, false)
                .unwrap()
                .slots(),
            1,
            "{source}"
        );
    }
}

#[test]
fn changed_context_suffix_does_not_reuse_old_quote_rules_or_rewrite_percent() {
    for suffix in [
        "SELECT %s",
        "SELECT '%s'",
        "SELECT \"%s\"",
        "SELECT %%",
        "SELECT %(name)s",
    ] {
        let source = format!("SET sql_mode='ANSI_QUOTES'; {suffix}");
        assert!(matches!(
            Template::compile(source.into_bytes(), codec(), false, false),
            Err(TemplateError::ContextChange {
                setting: "sql_mode",
                ..
            })
        ));
    }
    let source = "SELECT '中'; SET sql_mode=''; SELECT %s";
    let error = match Template::compile(source.as_bytes().to_vec(), codec(), false, false) {
        Err(error) => error,
        Ok(_) => panic!("the later directive must not use an unconfirmed context"),
    };
    assert!(matches!(error, TemplateError::ContextChange {
            offset, change_offset, setting: "sql_mode",
        } if offset == source.chars().position(|ch| ch == '%').unwrap()
             && change_offset == 16));
}

#[test]
fn prepared_protocol_keeps_server_validation_while_text_preview_uses_guard() {
    let source = b"SET NAMES latin1; SELECT %s".to_vec();
    let mut native = Compiler::for_prepared(source.clone(), codec(), false, false);
    let native = native.advance().unwrap().unwrap();
    assert_eq!(native.slots(), 1);
    let mut preview = Compiler::for_prepared_display(source, codec(), false, false);
    assert!(matches!(
        preview.advance(),
        Err(TemplateError::ContextChange { .. })
    ));
}

#[test]
fn prepared_preview_cannot_lose_its_raw_marker_guard_after_a_context_barrier() {
    let mut preview = Compiler::for_prepared_display(
        b"SET NAMES latin1; SELECT ?".to_vec(),
        codec(),
        false,
        false,
    );
    assert!(matches!(
        preview.advance(),
        Err(TemplateError::ContextChange { .. })
    ));
}

#[test]
fn context_barrier_survives_bounded_yields_without_a_suffix_allocation() {
    let source = format!("SET sql_mode=''; {}%s", " ".repeat(600_000)).into_bytes();
    let mut compiler = Compiler::new(source, codec(), false, false);
    assert!(compiler.advance().unwrap().is_none());
    assert!(compiler.advance().unwrap().is_none());
    assert!(compiler.advance().unwrap().is_none());
    assert!(matches!(
        finish(&mut compiler),
        Err(TemplateError::ContextChange { .. })
    ));
}

#[test]
fn long_quote_comment_and_directive_scans_yield_without_losing_context() {
    for (prefix, suffix, slots) in [
        ("SELECT '", "%s',%s", 1),
        ("SELECT /* ", "%s */ %s", 1),
        ("SELECT # ", "%s\n%s", 1),
        ("SELECT /*! '", "%s' */ %s", 1),
    ] {
        let source = format!("{prefix}{}{suffix}", "x".repeat(600_000)).into_bytes();
        let mut job = Compiler::new(source, codec(), false, false);
        let mut yields = 0;
        let template = loop {
            let before = job.position;
            let step = job.advance().unwrap();
            assert!(job.position - before <= 256 * 1024 + 4);
            match step {
                Some(template) => break template,
                None => yields += 1,
            }
        };
        assert!(yields >= 2);
        assert_eq!(template.slots(), slots);
    }
    let source = format!("SELECT %({})s", "x".repeat(600_000)).into_bytes();
    let mut job = Compiler::new(source, codec(), false, false);
    assert!(job.advance().unwrap().is_none());
    assert!(job.advance().unwrap().is_none());
    assert!(matches!(job.advance(), Err(TemplateError::Named { .. })));
}
#[test]
fn time_zone_hint_records_all_slots_of_only_its_statement() {
    let source =
        "SELECT %s; WITH c AS (SELECT %s) SELECT /*+ SET_VAR(time_zone='+01:00') */ %s; SELECT %s";
    let template = Template::compile(source.as_bytes().to_vec(), codec(), false, false).unwrap();
    let offset = source.find("SET_VAR").unwrap();
    assert_eq!(template.slots(), 4);
    assert_eq!(template.utc_override(0), None);
    assert_eq!(template.utc_override(1), Some(offset));
    assert_eq!(template.utc_override(2), Some(offset));
    assert_eq!(template.utc_override(3), None);
    assert_eq!(template.utc_override(4), None);
    assert_eq!(template.source(), source.as_bytes());
}

#[test]
fn time_zone_hint_facts_are_independent_of_prepared_context_barriers() {
    for preview in [false, true] {
        let source = "WITH c AS (SELECT %s) SELECT /*+ SET_VAR(`time_zone`='+08:00') */ %s";
        let mut compiler = if preview {
            Compiler::for_prepared_display(source.as_bytes().to_vec(), codec(), false, false)
        } else {
            Compiler::for_prepared(source.as_bytes().to_vec(), codec(), false, false)
        };
        let template = compiler.advance().unwrap().unwrap();
        assert_eq!(template.utc_override(0), source.find("SET_VAR"));
        assert_eq!(template.utc_override(1), source.find("SET_VAR"));
        let mut writer = template.prepare_request(1024).unwrap();
        assert_eq!(
            writer.advance().unwrap().unwrap(),
            [vec![0x16], source.replace("%s", "?").into_bytes()].concat()
        );
    }
}

#[test]
fn hint_offsets_are_encoded_bytes_until_unicode_diagnostics_are_requested() {
    let source = "SELECT '中😀',%s /*+ SET_VAR(time_zone=SYSTEM) */";
    let template = Template::compile(source.as_bytes().to_vec(), codec(), false, false).unwrap();
    let offset = source.find("SET_VAR").unwrap();
    assert_eq!(template.utc_override(0), Some(offset));
    assert_eq!(
        template
            .utc_override_cursor(0, codec())
            .unwrap()
            .advance()
            .unwrap(),
        Some(source[..offset].chars().count())
    );
}

#[test]
fn long_gbk_utc_override_cursor_yields_before_returning_the_character_offset() {
    let codec = Codec::new(crate::charset::resolve(Some("gbk"), None).unwrap().charset);
    let prefix = format!("SELECT  '{}', %s /*+ ", "界".repeat(WORK_BYTES));
    let mut encoded = Vec::new();
    codec
        .encode(
            &format!("{prefix}SET_VAR(time_zone=SYSTEM) */"),
            &mut encoded,
            usize::MAX,
        )
        .unwrap();
    let template = Template::compile(encoded, codec, false, false).unwrap();
    assert!(template.utc_override_cursor(1, codec).is_none());
    let mut cursor = template.utc_override_cursor(0, codec).unwrap();
    assert_eq!(cursor.advance().unwrap(), None);
    assert_eq!(cursor.advance().unwrap(), None);
    let expected = Some(prefix.chars().count());
    assert_eq!(cursor.advance().unwrap(), expected);
}

#[test]
fn exact_utc_and_same_comment_first_utc_duplicates_keep_no_fact_allocation() {
    for source in [
        "SELECT %s",
        "SELECT /*+ SET_VAR(time_zone='+00:00') */ %s",
        "SELECT /*+ SET_VAR(`time_zone`=`+00:00`) */ %s",
        "SELECT /*+ SET_VAR(time_zone=\"+00:00\") */ %s",
        "SELECT /*+ SET_VAR(time_zone='+00:00') SET_VAR(time_zone='+08:00') */ %s",
        "SELECT /*+ SET_VAR(sort_buffer_size=16M) SET_VAR(time_zone='+00:00') SET_VAR(time_zone=SYSTEM) */ %s",
        "SELECT /*+ SET_VAR(time_zone='+08:00') */ 1",
    ] {
        for ansi in [false, true] {
            let template =
                Template::compile(source.as_bytes().to_vec(), codec(), false, ansi).unwrap();
            assert!(
                (0..template.slots()).all(|slot| template.utc_override(slot).is_none()),
                "{source}"
            );
            assert_eq!(template.utc_overrides.capacity(), 0, "{source}");
            assert_eq!(template.source(), source.as_bytes());
        }
    }
}

#[test]
fn non_utc_or_unknown_values_do_not_gain_a_guessed_utc_guarantee() {
    for value in [
        "'+01:00'",
        "'UTC'",
        "SYSTEM",
        "0",
        "NULL",
        "CONCAT('+00:00')",
        "('+00:00')",
        "'+00:00' extra",
        "'+00:00'+0",
        "'+00:00''x'",
        "' +00:00'",
    ] {
        let source = format!("SELECT /*+ SET_VAR(time_zone={value}) */ %s");
        let template =
            Template::compile(source.as_bytes().to_vec(), codec(), false, false).unwrap();
        assert_eq!(template.utc_override(0), source.find("SET_VAR"), "{source}");
    }
    for body in [
        "SET_VAR(time_zone='+01:00') SET_VAR(time_zone='+00:00')",
        "SET_VAR(time_zone=unknown) SET_VAR(time_zone='+00:00')",
    ] {
        let source = format!("SELECT /*+ {body} */ %s");
        let template =
            Template::compile(source.as_bytes().to_vec(), codec(), false, false).unwrap();
        assert_eq!(template.utc_override(0), source.find("SET_VAR"));
    }
    let source = "SELECT /*+ SET_VAR(time_zone='+00:00' */ %s";
    let template = Template::compile(source.as_bytes().to_vec(), codec(), false, false).unwrap();
    assert_eq!(
        template.utc_override(0),
        source.find("SET_VAR"),
        "missing ')' is not a proven UTC hint"
    );
}

#[test]
fn different_comments_do_not_inherit_a_first_comments_applicability() {
    let source = "SELECT /*+ SET_VAR(time_zone='+00:00') */ %s /*+ SET_VAR(time_zone='+02:00') */; SELECT %s";
    let template = Template::compile(source.as_bytes().to_vec(), codec(), false, false).unwrap();
    assert_eq!(template.utc_override(0), source.rfind("SET_VAR"));
    assert_eq!(template.utc_override(1), None);
}

#[test]
fn hint_quoted_names_follow_the_official_identifier_rule() {
    for name in ["time_zone", "`TIME_ZONE`", "\"time_zone\""] {
        for ansi in [false, true] {
            let source = format!("SELECT /*+ SET_VAR({name}='+01:00') */ %s");
            let template =
                Template::compile(source.as_bytes().to_vec(), codec(), false, ansi).unwrap();
            assert_eq!(
                template.utc_override(0),
                if name.starts_with('"') && !ansi {
                    None
                } else {
                    source.find("SET_VAR")
                },
                "{source}, ansi={ansi}"
            );
        }
    }
    for source in [
        "SELECT /*+ SET_VAR('time_zone'='+01:00') */ %s",
        "SELECT /*+ `SET_VAR`(time_zone='+01:00') */ %s",
        "SELECT /*+ SET_VAR(`time``_zone`='+01:00') */ %s",
    ] {
        assert_eq!(
            Template::compile(source.as_bytes().to_vec(), codec(), false, false)
                .unwrap()
                .utc_override(0),
            None,
            "{source}"
        );
    }
}

#[test]
fn protected_hint_text_and_ordinary_sql_rules_remain_distinct() {
    for source in [
        "SELECT '/*+ SET_VAR(time_zone=SYSTEM) */',%s",
        "SELECT /* SET_VAR(time_zone=SYSTEM) */ %s",
        "SELECT -- /*+ SET_VAR(time_zone=SYSTEM) */\n%s",
        "SELECT # /*+ SET_VAR(time_zone=SYSTEM) */\n%s",
        "SELECT /*+ QB_NAME(`SET_VAR(time_zone=SYSTEM)`) */ %s",
        "SELECT /*+ SET_VAR(sort_buffer_size=16M) */ %s",
        "SELECT /*+ SET_VAR(sql_mode='NO_BACKSLASH_ESCAPES') */ %s; SELECT %s",
    ] {
        let template =
            Template::compile(source.as_bytes().to_vec(), codec(), false, false).unwrap();
        assert!(
            (0..template.slots()).all(|slot| template.utc_override(slot).is_none()),
            "{source}"
        );
        assert_eq!(template.utc_overrides.capacity(), 0);
    }
    let source = r"SELECT /*+ SET_VAR(sort_buffer_size='x\') SET_VAR(time_zone='+01:00') */ %s";
    for no_backslash in [false, true] {
        let template =
            Template::compile(source.as_bytes().to_vec(), codec(), no_backslash, false).unwrap();
        assert_eq!(template.utc_override(0), source.find("SET_VAR(time_zone"));
        assert_eq!(template.source(), source.as_bytes());
    }
    assert_eq!(
        Template::compile(br"SELECT 'x\'%s',%s".to_vec(), codec(), false, false)
            .unwrap()
            .slots(),
        1,
        "ordinary SQL still recognizes backslash escapes"
    );
}

#[test]
fn late_hint_ranges_survive_bounded_scans_and_remain_after_merge_metadata_is_taken() {
    let source = format!(
        "WITH c AS (SELECT %s) SELECT /*+ SET_VAR(sort_buffer_size='{}') SET_VAR(time_zone='+01:00') */ %s; SELECT %s",
        "x".repeat(600_000)
    );
    let mut compiler = Compiler::for_batch(source.as_bytes().to_vec(), codec(), false, false);
    let mut yields = 0;
    let mut template = loop {
        let before = compiler.position;
        let value = compiler.advance().unwrap();
        assert!(compiler.position - before <= 256 * 1024 + 4);
        if let Some(template) = value {
            break template;
        }
        yields += 1;
    };
    assert!(yields >= 2);
    let offset = source.find("SET_VAR(time_zone").unwrap();
    let mut cursor = template.merge_cursor();
    while cursor.step(WORK_BYTES).is_none() {}
    assert_eq!(template.utc_override(0), Some(offset));
    assert_eq!(template.utc_override(1), Some(offset));
    assert_eq!(template.utc_override(2), None);
    assert_eq!(template.source(), source.as_bytes());
}
#[test]
fn non_ascii_set_var_names_have_no_unproved_target_or_duplicate_identity() {
    for (source, last) in [
        ("SELECT /*+ SET_VAR(timé_zone='+02:00') */ %s", false),
        (
            "SELECT /*+ SET_VAR(`timé_zone`='+00:00') SET_VAR(time_zone='+01:00') */ %s",
            false,
        ),
        (
            "SELECT /*+ SET_VAR(time_zone='+00:00') SET_VAR(timé_zone='+01:00') */ %s",
            true,
        ),
        (
            "SELECT /*+ SET_VAR(sórt_buffer_size='+00:00') SET_VAR(time_zone='+01:00') */ %s",
            false,
        ),
    ] {
        let template =
            Template::compile(source.as_bytes().to_vec(), codec(), false, false).unwrap();
        assert_eq!(
            template.utc_override(0),
            if last {
                source.rfind("SET_VAR")
            } else {
                source.find("SET_VAR")
            },
            "{source}"
        );
    }
}

#[test]
fn non_ascii_session_set_targets_keep_the_existing_scope_and_value_rules() {
    for source in [
        "SET sql_móde='NO_BACKSLASH_ESCAPES'; SELECT %s",
        "SET SESSION `time_zóne`='+00:00'; SELECT %s",
        "SET @@SESSION.`cháracter_set_client`=latin1; SELECT %s",
        "SET @label=1, sql_móde=''; SELECT %s",
        "SET @@GLOBAL.net_read_timeout=30, sql_móde=''; SELECT %s",
    ] {
        assert!(
            matches!(
                Template::compile(source.as_bytes().to_vec(), codec(), false, false),
                Err(TemplateError::ContextChange { .. })
            ),
            "{source}"
        );
    }
    for source in [
        "SET GLOBAL sql_móde=''; SELECT %s",
        "SET @@GLOBAL.`time_zóne`=''; SELECT %s",
        "SET GLOBAL net_read_timeout=30, sql_móde=''; SELECT %s",
        "SET @sql_móde='text'; SELECT %s",
        "SET @x=@@session.sql_móde; SELECT %s",
    ] {
        assert!(
            Template::compile(source.as_bytes().to_vec(), codec(), false, false).is_ok(),
            "{source}"
        );
    }
}

fn finish(job: &mut Compiler) -> Result<Template, TemplateError> {
    loop {
        if let Some(template) = job.advance()? {
            return Ok(template);
        }
    }
}

fn context(codec: Codec) -> crate::bind::Context {
    crate::bind::Context {
        codec,
        no_backslash_escapes: false,
        vector_supported: false,
        ansi_quotes: false,
        utc_confirmed: true,
        limit: usize::MAX,
    }
}

#[test]
fn validation_only_modes_do_not_allocate_pieces() {
    let context = context(codec());
    let fragment = b"1, '%%s', '%(name)s'".to_vec();
    let validated = finish(&mut Compiler::for_fragment(fragment.clone(), &context)).unwrap();
    assert_eq!(validated.pieces.capacity(), 0);
    assert!(!validated.fragment_is_scalar());
    assert_eq!(validated.into_source(), fragment);
    let request = b"\x03SELECT 1.e+2, t.e + 2, '%s'".to_vec();
    let mut job = Compiler::for_spliced_query(
        request.clone(),
        vec![SpliceBoundary {
            offset: 8,
            fragment: true,
        }],
        &context,
    )
    .unwrap();
    let validated = finish(&mut job).unwrap();
    assert_eq!(validated.pieces.capacity(), 0);
    assert_eq!(validated.into_source(), request);
}

#[test]
fn splice_literal_introducers_respect_quote_mode() {
    let mut context = context(codec());
    for ansi_quotes in [false, true] {
        context.ansi_quotes = ansi_quotes;
        for word in ["_utf8mb4", "_LaTiN1", "_unknown", "N", "B", "X"] {
            for quote in ['\'', '"'] {
                let sql = format!("\x03SELECT {word}{quote}1{quote}");
                let offset = sql.find(quote).unwrap();
                let mut job = Compiler::for_spliced_query(
                    sql.as_bytes().to_vec(),
                    vec![SpliceBoundary {
                        offset,
                        fragment: true,
                    }],
                    &context,
                )
                .unwrap();
                let crosses = match word {
                    "_unknown" => false,
                    "N" | "B" | "X" => quote == '\'',
                    _ => quote == '\'' || !ansi_quotes,
                };
                let result = finish(&mut job);
                if crosses {
                    assert!(
                        matches!(result, Err(TemplateError::Fragment { offset: actual, .. }) if actual == offset - 1)
                    );
                } else {
                    assert_eq!(result.unwrap().into_source(), sql.as_bytes());
                }
            }
        }
    }
}

#[test]
fn splice_exponent_check_distinguishes_numeric_words_and_identifiers() {
    let context = context(codec());
    for (sql, offset, crosses) in [
        (b"\x03SELECT 1e+2".as_slice(), 10, true),
        (b"\x03SELECT 1e+2".as_slice(), 11, true),
        (b"\x03SELECT 1.2".as_slice(), 10, true),
        (b"\x03SELECT 0x1e+2".as_slice(), 13, false),
        (b"\x03SELECT t.e + 2".as_slice(), 14, false),
    ] {
        let mut job = Compiler::for_spliced_query(
            sql.to_vec(),
            vec![SpliceBoundary {
                offset,
                fragment: true,
            }],
            &context,
        )
        .unwrap();
        let result = finish(&mut job);
        if crosses {
            assert!(
                matches!(result, Err(TemplateError::Fragment { offset: actual, .. }) if actual == offset - 1)
            );
        } else {
            assert_eq!(result.unwrap().into_source(), sql);
        }
    }
}

fn compiler_error(job: &mut Compiler) -> (usize, TemplateError) {
    for call in 1..=12 {
        match job.advance() {
            Ok(None) => (),
            Ok(Some(_)) => panic!("invalid SQL was accepted"),
            Err(error) => {
                assert!(matches!(
                    job.advance(),
                    Err(TemplateError::Wire(WireError::Malformed(
                        "template compiler already consumed"
                    )))
                ));
                return (call, error);
            }
        }
    }
    panic!("compiler diagnostic did not complete");
}

#[test]
fn long_gbk_fragment_splice_diagnostics_yield_in_scan_and_finish() {
    let context = context(Codec::new(
        crate::charset::resolve(Some("gbk"), None).unwrap().charset,
    ));
    let quoted = "界".repeat(WORK_BYTES);
    // The numeric splice joins a token while scanning. The end splice is
    // still inside an open quote and is first checked during finalization.
    for (before, after) in [("1", "2"), ("'", "")] {
        let prefix = format!("\x03SELECT '{quoted}', {before}");
        let mut request = Vec::new();
        context
            .codec
            .encode(&prefix, &mut request, context.limit)
            .unwrap();
        let offset = request.len();
        request.extend_from_slice(after.as_bytes());
        let mut job = Compiler::for_spliced_query(
            request,
            vec![SpliceBoundary {
                offset,
                fragment: true,
            }],
            &context,
        )
        .unwrap();
        let (call, error) = compiler_error(&mut job);
        assert!(call >= 5, "diagnostic returned on call {call}");
        assert!(matches!(
            error,
            TemplateError::Fragment {
                offset,
                reason: "SQL token crosses a dynamic fragment boundary",
            } if offset == prefix[1..].chars().count()
        ));
    }
}

#[test]
fn long_gbk_context_splice_diagnostics_share_the_budget_across_both_offsets() {
    let context = context(Codec::new(
        crate::charset::resolve(Some("gbk"), None).unwrap().charset,
    ));
    let quoted = "界".repeat(WORK_BYTES);
    // In the second request the semicolon establishes the barrier at EOF, so
    // the diagnostic is first reached during finalization.
    for (before, after) in [(" SELECT ", "7"), ("", "")] {
        let prefix = format!("\x03SELECT '{quoted}'; SET sql_mode='ANSI_QUOTES';{before}");
        let change = prefix.find("sql_mode").unwrap();
        let mut request = Vec::new();
        context
            .codec
            .encode(&prefix, &mut request, context.limit)
            .unwrap();
        let offset = request.len();
        request.extend_from_slice(after.as_bytes());
        let mut job = Compiler::for_spliced_query(
            request,
            vec![SpliceBoundary {
                offset,
                fragment: false,
            }],
            &context,
        )
        .unwrap();
        let (call, error) = compiler_error(&mut job);
        assert!(call >= 7, "diagnostic returned on call {call}");
        assert!(matches!(
            error,
            TemplateError::ContextChange { offset, change_offset, setting: "sql_mode" }
                if offset == prefix[1..].chars().count()
                    && change_offset == prefix[1..change].chars().count()
        ));
    }
}

#[test]
fn long_text_spans_yield_at_work_bound_and_match_legacy_output() {
    let prefix = format!("SELECT '中文{}', ", "a".repeat(WORK_BYTES * 2));
    let tail = format!(
        ", {} /* {} */",
        "%%".repeat(WORK_BYTES + 1),
        "b".repeat(WORK_BYTES * 2)
    );
    let sql = format!("{prefix}%s{tail}");
    let template = Template::compile(sql.as_bytes().to_vec(), codec(), false, false).unwrap();

    for range in [
        None,
        Some(9..sql.len() - 6),
        Some(prefix.len() + 2..prefix.len() + 8),
    ] {
        let mut cursor = match &range {
            Some(range) => template.range_cursor(range.clone()),
            None => template.text_cursor(),
        };
        let mut actual = vec![3];
        let mut slots = Vec::new();
        let mut yields = 0;
        loop {
            let before = actual.len();
            let step = cursor.advance(&mut actual, usize::MAX).unwrap();
            assert!(actual.len() - before <= WORK_BYTES);
            match step {
                TextStep::Pending => yields += 1,
                TextStep::Slot(offset) => {
                    slots.push(offset);
                    actual.extend_from_slice(b"123");
                }
                TextStep::Done => break,
            }
        }
        let mut expected = vec![3];
        let mut legacy = 0;
        let mut legacy_slots = Vec::new();
        loop {
            let slot = match &range {
                Some(range) => {
                    template.append_range_until_slot(range, &mut legacy, &mut expected, usize::MAX)
                }
                None => template.append_until_slot(&mut legacy, &mut expected, usize::MAX),
            }
            .unwrap();
            let Some(offset) = slot else { break };
            legacy_slots.push(offset);
            expected.extend_from_slice(b"123");
        }
        if expected.len() > WORK_BYTES {
            assert!(yields >= 5);
        } else {
            assert_eq!(yields, 0);
        }
        assert_eq!(actual, expected);
        assert_eq!(slots, legacy_slots);
    }

    let limit = WORK_BYTES + 1;
    let mut actual = vec![3];
    let mut expected = actual.clone();
    let bounded = template.text_cursor().advance(&mut actual, limit);
    let legacy = template.append_until_slot(&mut 0, &mut expected, limit);
    assert!(matches!(
        (bounded, legacy),
        (
            Err(WireError::Limit { required, limit: actual_limit }),
            Err(WireError::Limit { required: legacy_required, limit: legacy_limit }),
        ) if required == prefix.len() + 1 && required == legacy_required && actual_limit == legacy_limit
    ));
    assert_eq!(actual, expected);
}

#[test]
fn non_utf8_lexical_offsets_count_original_characters() {
    let codec = Codec::new(crate::charset::resolve(Some("gbk"), None).unwrap().charset);
    let prefix = format!("SELECT  '{}', ", "界".repeat(WORK_BYTES));
    let mut encoded = Vec::new();
    codec
        .encode(&format!("{prefix}%(name)s"), &mut encoded, usize::MAX)
        .unwrap();
    assert!(encoded.len() > prefix.chars().count() + WORK_BYTES / 2);
    let encoded_prefix = encoded.len() - b"%(name)s".len();
    let mut cursor = position::PositionCursor::new(0, encoded_prefix);
    let mut counted_bytes = 0;
    let mut yields = 0;
    loop {
        let mut budget = WORK_BYTES;
        let step = cursor.advance(&encoded, codec, &mut budget).unwrap();
        counted_bytes += WORK_BYTES - budget;
        if let Some(characters) = step {
            assert_eq!(characters, prefix.chars().count());
            break;
        }
        // The odd byte count before the first GBK character forces a
        // character to straddle the first nominal boundary.
        assert_eq!(budget, usize::from(yields == 0));
        yields += 1;
        if yields == 1 {
            assert_eq!(counted_bytes, WORK_BYTES - 1);
        }
    }
    assert_eq!(yields, 2);
    assert_eq!(counted_bytes, encoded_prefix);

    let mut compiler = Compiler::new(encoded, codec, false, false);
    for _ in 0..4 {
        assert!(compiler.advance().unwrap().is_none());
    }
    assert!(matches!(
        finish(&mut compiler),
        Err(TemplateError::Named { offset }) if offset == prefix.chars().count()
    ));

    let prefix = format!(
        "SELECT '{}'; SET NAMES gbk; SELECT ",
        "界".repeat(WORK_BYTES)
    );
    let mut encoded = Vec::new();
    codec
        .encode(&format!("{prefix}%s"), &mut encoded, usize::MAX)
        .unwrap();
    let change = prefix.find("NAMES").unwrap();
    assert!(matches!(
        finish(&mut Compiler::new(encoded, codec, false, false)),
        Err(TemplateError::ContextChange { offset, change_offset, .. })
            if offset == prefix.chars().count() && change_offset == prefix[..change].chars().count()
    ));

    let malformed = b"SELECT '\x81\x30', %(name)s".to_vec();
    let mut ordinary = Compiler::new(malformed, codec, false, false);
    let mut spliced = Compiler::for_spliced_query(
        b"\x03SELECT '\x81\x30', 12".to_vec(),
        vec![SpliceBoundary {
            offset: 15,
            fragment: true,
        }],
        &context(codec),
    )
    .unwrap();
    for (job, invalid_byte) in [(&mut ordinary, 8), (&mut spliced, 8)] {
        let (_, error) = compiler_error(job);
        let TemplateError::Wire(WireError::Decode(error)) = error else {
            panic!("expected a codec diagnostic");
        };
        assert!(matches!(
            error
                .get_ref()
                .and_then(|cause| cause.downcast_ref::<crate::charset::codec::CodecError>()),
            Some(crate::charset::codec::CodecError::Decode { start, .. }) if *start == invalid_byte
        ));
    }
}

#[test]
fn unbound_preparation_preserves_source_without_allocating_pieces() {
    let sql = b"SELECT 'literal ? and %s', 10 %% 3";
    let template = finish(&mut Compiler::for_unbound_prepared(
        sql.to_vec(),
        codec(),
        false,
        false,
    ))
    .unwrap();
    assert_eq!(template.pieces.capacity(), 0);
    assert!(template.pieces.is_empty());
    assert_eq!(template.slots(), 0);
    let mut request = template.prepare_unbound_request(sql.len() + 1).unwrap();
    assert_eq!(
        request.advance().unwrap().unwrap(),
        [b"\x16".as_slice(), sql.as_slice()].concat()
    );
}

#[test]
fn short_text_uses_one_fixed_piece_and_keeps_existing_output_storage() {
    let source = b"SELECT 1".to_vec();
    let source_pointer = source.as_ptr();
    let template = Template::compile(source, codec(), false, false).unwrap();
    assert_eq!(template.source.as_ptr(), source_pointer);
    assert!(
        matches!(template.pieces.as_slice(), [piece] if matches!(piece.view(), Fragment::Bytes(bytes) if bytes == (0..8)))
    );
    assert!(!template.has_merge_tokens());
    assert_eq!(template.utc_overrides.capacity(), 0);

    let mut output = Vec::with_capacity(9);
    output.push(3);
    let output_pointer = output.as_ptr();
    let mut cursor = template.text_cursor();
    assert_eq!(cursor.advance(&mut output, 9).unwrap(), TextStep::Done);
    assert_eq!(output, b"\x03SELECT 1");
    assert_eq!(output.as_ptr(), output_pointer);
}

#[test]
fn splice_rejects_command_byte_boundaries() {
    for fragment in [true, false] {
        assert!(matches!(
            Compiler::for_spliced_query(
                b"\x03SELECT 1".to_vec(),
                vec![SpliceBoundary {
                    offset: 0,
                    fragment
                }],
                &context(codec()),
            ),
            Err(WireError::Malformed("invalid SQL splice boundaries"))
        ));
    }
}

#[test]
fn unbound_empty_sql_emits_only_the_command() {
    let mut compiler = Compiler::for_unbound_prepared(Vec::new(), codec(), false, false);
    let template = compiler.advance().unwrap().unwrap();
    let mut writer = template.prepare_unbound_request(1).unwrap();
    assert_eq!(writer.advance().unwrap(), Some(vec![0x16]));
    assert!(writer.advance().is_err());
    assert!(Piece::bytes(0..0).is_err());
    assert!(Piece::new(u32::MAX as usize, 1).is_err());
}
