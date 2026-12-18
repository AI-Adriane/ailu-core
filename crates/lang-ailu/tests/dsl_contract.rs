//! Public-API contract tests for the prompt/agent/chain DSL compiler: AST builders,
//! validator diagnostics, template engine and compile entry points.

use ailu_lang_ailu::{
    build_agent_ast, build_chain_ast, build_prompt_ast, compile_agent_yaml, compile_chain_yaml,
    compile_file, compile_prompt_yaml, detect_kind, detect_unresolved_template_variables,
    parse_yaml, render_template, transform_agent, transform_chain, transform_prompt,
    validate_agent_ast, validate_chain_ast, validate_prompt_ast, AgentAst, CompileOutput,
    Diagnostic, DiagnosticCode, DslError, DslKind, Loc, RenderResult, Severity,
};
use serde_json::{json, Map, Value};

fn vars(value: Value) -> Map<String, Value> {
    value.as_object().cloned().expect("object")
}

fn render(template: &str, variables: Value) -> RenderResult {
    render_template(template, &vars(variables), &Loc::start_of("t.yaml"))
}

fn error(code: DiagnosticCode, message: &str, file: &str) -> Diagnostic {
    Diagnostic {
        code,
        message: message.to_owned(),
        loc: Loc::start_of(file),
        severity: Severity::Error,
    }
}

// ---------------------------------------------------------------- parser

#[test]
fn every_builder_pins_every_node_to_line_one_column_one_of_its_file() {
    let prompt = build_prompt_ast(&json!({}), "p.yaml");
    assert_eq!(prompt.loc, Loc::start_of("p.yaml"));
    let agent = build_agent_ast(&json!({}), "a.yaml");
    assert_eq!(agent.loc, Loc::start_of("a.yaml"));
    let chain = build_chain_ast(&json!({ "steps": [{}, { "agentId": "x" }] }), "c.yaml");
    assert_eq!(chain.loc, Loc::start_of("c.yaml"));
    assert_eq!(chain.steps.len(), 2);
    for step in &chain.steps {
        assert_eq!(step.loc, Loc::start_of("c.yaml"));
    }
    assert_eq!(Loc::start_of("c.yaml").to_string(), "c.yaml:1:1");
}

#[test]
fn builders_read_each_field_from_its_own_key() {
    let agent = build_agent_ast(
        &json!({ "id": "a1", "description": "does things", "prompt": "p1", "tools": ["t"] }),
        "a.yaml",
    );
    assert_eq!(agent.id, "a1");
    assert_eq!(agent.description, "does things");
    assert_eq!(agent.prompt, "p1");
    assert_eq!(agent.tools, vec!["t".to_owned()]);

    let prompt = build_prompt_ast(
        &json!({ "name": "N", "template": "T {{v}}", "variables": ["v"] }),
        "p.yaml",
    );
    assert_eq!(
        (prompt.name.as_str(), prompt.template.as_str()),
        ("N", "T {{v}}")
    );

    let chain = build_chain_ast(
        &json!({ "id": "c1", "steps": [{ "agentId": "s1" }, { "agentId": "s2" }] }),
        "c.yaml",
    );
    assert_eq!(chain.id, "c1");
    let ids: Vec<_> = chain.steps.iter().map(|s| s.agent_id.as_str()).collect();
    assert_eq!(ids, ["s1", "s2"]);
}

#[test]
fn builders_fall_back_to_defaults_for_a_non_object_document_and_non_string_fields() {
    for raw in [json!("just text"), json!([1, 2]), json!(null), json!(7)] {
        let prompt = build_prompt_ast(&raw, "p.yaml");
        assert_eq!((prompt.name.as_str(), prompt.template.as_str()), ("", ""));
        assert!(prompt.variables.is_empty());
        let agent = build_agent_ast(&raw, "a.yaml");
        assert_eq!(
            (
                agent.id.as_str(),
                agent.description.as_str(),
                agent.prompt.as_str()
            ),
            ("", "", "")
        );
        assert!(agent.tools.is_empty());
        let chain = build_chain_ast(&raw, "c.yaml");
        assert_eq!(chain.id, "");
        assert!(chain.steps.is_empty());
    }

    let agent = build_agent_ast(
        &json!({ "id": 5, "prompt": ["x"], "tools": "search" }),
        "a.yaml",
    );
    assert_eq!((agent.id.as_str(), agent.prompt.as_str()), ("", ""));
    assert!(agent.tools.is_empty());

    // A step that is not an object still yields a step, with defaults.
    let chain = build_chain_ast(&json!({ "id": "c", "steps": ["a", 3, null] }), "c.yaml");
    assert_eq!(chain.steps.len(), 3);
    assert!(chain
        .steps
        .iter()
        .all(|s| s.agent_id.is_empty() && s.input.is_none()));
    // A non-array `steps` collapses to no steps.
    assert!(
        build_chain_ast(&json!({ "steps": { "agentId": "a" } }), "c.yaml")
            .steps
            .is_empty()
    );
}

#[test]
fn parse_yaml_error_carries_the_file_label_and_the_yaml_cause() {
    let source = "id: c\nsteps: [ {agentId: a";
    let cause = serde_yaml::from_str::<Value>(source).unwrap_err();
    let message = parse_yaml(source, "broken.yaml").unwrap_err();
    assert_eq!(message, format!("Invalid YAML in broken.yaml: {cause}"));
    assert!(parse_yaml("a: 1\n", "ok.yaml").is_ok());
}

// ------------------------------------------------------------- validator

#[test]
fn prompt_diagnostics_have_exact_code_message_location_and_severity() {
    let diagnostics = validate_prompt_ast(&build_prompt_ast(&json!({}), "p.yaml"));
    assert_eq!(
        diagnostics,
        vec![
            error(
                DiagnosticCode::PromptNameRequired,
                "Prompt name is required.",
                "p.yaml"
            ),
            error(
                DiagnosticCode::PromptTemplateRequired,
                "Prompt template is required.",
                "p.yaml"
            ),
        ]
    );
}

#[test]
fn agent_diagnostics_have_exact_code_message_location_and_severity() {
    let diagnostics = validate_agent_ast(&build_agent_ast(&json!({}), "a.yaml"));
    assert_eq!(
        diagnostics,
        vec![
            error(
                DiagnosticCode::AgentIdRequired,
                "Agent id is required.",
                "a.yaml"
            ),
            error(
                DiagnosticCode::AgentPromptRequired,
                "Agent prompt reference is required.",
                "a.yaml"
            ),
        ]
    );
}

#[test]
fn chain_diagnostics_have_exact_code_message_location_and_severity() {
    let diagnostics = validate_chain_ast(&build_chain_ast(&json!({}), "c.yaml"));
    assert_eq!(
        diagnostics,
        vec![
            error(
                DiagnosticCode::ChainIdRequired,
                "Chain id is required.",
                "c.yaml"
            ),
            error(
                DiagnosticCode::ChainStepsRequired,
                "Chain must contain at least one step.",
                "c.yaml"
            ),
        ]
    );
}

#[test]
fn whitespace_only_fields_count_as_missing() {
    let blank = "  \t\n ";
    let prompt = build_prompt_ast(&json!({ "name": blank, "template": blank }), "p.yaml");
    let codes: Vec<_> = validate_prompt_ast(&prompt)
        .iter()
        .map(|d| d.code)
        .collect();
    assert_eq!(
        codes,
        [
            DiagnosticCode::PromptNameRequired,
            DiagnosticCode::PromptTemplateRequired
        ]
    );

    // Each field is judged on its own: only the blank one is reported.
    let only_name = build_prompt_ast(&json!({ "name": blank, "template": "t" }), "p.yaml");
    let codes: Vec<_> = validate_prompt_ast(&only_name)
        .iter()
        .map(|d| d.code)
        .collect();
    assert_eq!(codes, [DiagnosticCode::PromptNameRequired]);
    let only_template = build_prompt_ast(&json!({ "name": "n", "template": blank }), "p.yaml");
    let codes: Vec<_> = validate_prompt_ast(&only_template)
        .iter()
        .map(|d| d.code)
        .collect();
    assert_eq!(codes, [DiagnosticCode::PromptTemplateRequired]);

    let agent = build_agent_ast(&json!({ "id": blank, "prompt": "p" }), "a.yaml");
    let codes: Vec<_> = validate_agent_ast(&agent).iter().map(|d| d.code).collect();
    assert_eq!(codes, [DiagnosticCode::AgentIdRequired]);
    let agent = build_agent_ast(&json!({ "id": "a", "prompt": blank }), "a.yaml");
    let codes: Vec<_> = validate_agent_ast(&agent).iter().map(|d| d.code).collect();
    assert_eq!(codes, [DiagnosticCode::AgentPromptRequired]);

    let chain = build_chain_ast(
        &json!({ "id": blank, "steps": [{ "agentId": "a" }] }),
        "c.yaml",
    );
    let codes: Vec<_> = validate_chain_ast(&chain).iter().map(|d| d.code).collect();
    assert_eq!(codes, [DiagnosticCode::ChainIdRequired]);
    let chain = build_chain_ast(
        &json!({ "id": "c", "steps": [{ "agentId": blank }] }),
        "c.yaml",
    );
    let codes: Vec<_> = validate_chain_ast(&chain).iter().map(|d| d.code).collect();
    assert_eq!(codes, [DiagnosticCode::ChainStepAgentRequired]);
}

#[test]
fn well_formed_documents_have_no_diagnostics() {
    let prompt = build_prompt_ast(&json!({ "name": "n", "template": "t" }), "p.yaml");
    assert!(validate_prompt_ast(&prompt).is_empty());
    let agent = build_agent_ast(&json!({ "id": "a", "prompt": "p" }), "a.yaml");
    assert!(validate_agent_ast(&agent).is_empty());
    let chain = build_chain_ast(
        &json!({ "id": "c", "steps": [{ "agentId": "a" }] }),
        "c.yaml",
    );
    assert!(validate_chain_ast(&chain).is_empty());
}

#[test]
fn chain_reports_every_blank_step_in_order_at_the_step_location() {
    let mut chain = build_chain_ast(
        &json!({ "id": "c", "steps": [
            { "agentId": "a" }, { "agentId": " " }, {}, { "agentId": "b" }, { "agentId": "" }
        ] }),
        "c.yaml",
    );
    chain.loc = Loc {
        line: 1,
        col: 1,
        file: "chain-loc".to_owned(),
    };
    for (index, step) in chain.steps.iter_mut().enumerate() {
        step.loc = Loc {
            line: 10 + index as u32,
            col: 3,
            file: "step-loc".to_owned(),
        };
    }
    let diagnostics = validate_chain_ast(&chain);
    let lines: Vec<_> = diagnostics.iter().map(|d| d.loc.line).collect();
    assert_eq!(lines, [11, 12, 14]);
    for diagnostic in &diagnostics {
        assert_eq!(diagnostic.code, DiagnosticCode::ChainStepAgentRequired);
        assert_eq!(
            diagnostic.message,
            "Each chain step must reference an agentId."
        );
        assert_eq!(diagnostic.severity, Severity::Error);
        assert_eq!(
            (diagnostic.loc.col, diagnostic.loc.file.as_str()),
            (3, "step-loc")
        );
    }
}

#[test]
fn diagnostics_serialize_with_the_wire_names() {
    let codes = [
        (DiagnosticCode::PromptNameRequired, "PROMPT_NAME_REQUIRED"),
        (
            DiagnosticCode::PromptTemplateRequired,
            "PROMPT_TEMPLATE_REQUIRED",
        ),
        (DiagnosticCode::AgentIdRequired, "AGENT_ID_REQUIRED"),
        (DiagnosticCode::AgentPromptRequired, "AGENT_PROMPT_REQUIRED"),
        (DiagnosticCode::ChainIdRequired, "CHAIN_ID_REQUIRED"),
        (DiagnosticCode::ChainStepsRequired, "CHAIN_STEPS_REQUIRED"),
        (
            DiagnosticCode::ChainStepAgentRequired,
            "CHAIN_STEP_AGENT_REQUIRED",
        ),
        (DiagnosticCode::UnresolvedVariable, "UNRESOLVED_VARIABLE"),
        (
            DiagnosticCode::UndeclaredTemplateVariable,
            "UNDECLARED_TEMPLATE_VARIABLE",
        ),
    ];
    for (code, wire) in codes {
        assert_eq!(serde_json::to_value(code).unwrap(), json!(wire));
    }
    assert_eq!(
        serde_json::to_value(Severity::Error).unwrap(),
        json!("error")
    );
    assert_eq!(
        serde_json::to_value(Severity::Warning).unwrap(),
        json!("warning")
    );
    let diagnostic = error(DiagnosticCode::AgentIdRequired, "m", "a.yaml");
    assert_eq!(
        serde_json::to_value(&diagnostic).unwrap(),
        json!({
            "code": "AGENT_ID_REQUIRED",
            "message": "m",
            "loc": { "line": 1, "col": 1, "file": "a.yaml" },
            "severity": "error"
        })
    );
}

// ---------------------------------------------------------- template engine

#[test]
fn render_keeps_text_between_and_after_tokens() {
    let result = render("A {{a}}, B {{ b }} end", json!({ "a": "1", "b": "2" }));
    assert_eq!(result.content, "A 1, B 2 end");
    assert!(result.diagnostics.is_empty());
    assert_eq!(
        render("{{a}}{{b}}", json!({ "a": "x", "b": "y" })).content,
        "xy"
    );
    assert_eq!(render("no tokens", json!({})).content, "no tokens");
    assert_eq!(render("", json!({})).content, "");
}

#[test]
fn render_leaves_unclosed_or_half_closed_tokens_literal() {
    assert_eq!(render("Hi {{a", json!({ "a": 1 })).content, "Hi {{a");
    assert_eq!(render("x{{a}y", json!({ "a": 1 })).content, "x{{a}y");
    assert_eq!(render("{a} {b}", json!({ "a": 1 })).content, "{a} {b}");
    assert_eq!(render("tail {{a}}", json!({ "a": 1 })).content, "tail 1");
}

#[test]
fn render_stringifies_values_like_js() {
    let values = json!({
        "s": "text", "n": 3, "f": 1.5, "t": true, "b": false, "z": null,
        "arr": [1, null, "x"], "nested": [[1, 2], 3], "obj": { "k": 1 }
    });
    let cases = [
        ("s", "text"),
        ("n", "3"),
        ("f", "1.5"),
        ("t", "true"),
        ("b", "false"),
        ("z", "null"),
        ("arr", "1,,x"),
        ("nested", "1,2,3"),
        ("obj", "[object Object]"),
    ];
    for (name, expected) in cases {
        let result = render(&format!("<{{{{{name}}}}}>"), values.clone());
        assert_eq!(result.content, format!("<{expected}>"), "variable {name}");
        assert!(result.diagnostics.is_empty(), "variable {name}");
    }
}

#[test]
fn render_truncate_clips_to_the_first_n_characters() {
    let cases = [
        ("{{x | truncate: 4}}", "Ailu"),
        ("{{x | truncate: 3}}", "Ail"),
        ("{{x|truncate:1}}", "A"),
        ("{{x | truncate: 0}}", ""),
        ("{{x | truncate: 2abc}}", "Ai"),
        ("{{x | truncate: +2}}", "Ai"),
        ("{{x | truncate: 99999999999999999999}}", "Ailu"),
    ];
    for (template, expected) in cases {
        assert_eq!(
            render(template, json!({ "x": "Ailu" })).content,
            expected,
            "{template}"
        );
    }
    // Numbers are stringified before clipping.
    assert_eq!(
        render("{{x | truncate: 2}}", json!({ "x": 12345 })).content,
        "12"
    );
    // The clip counts characters, not bytes.
    assert_eq!(
        render("{{x | truncate: 2}}", json!({ "x": "éàü" })).content,
        "éà"
    );
}

#[test]
fn render_ignores_filters_that_are_not_a_valid_truncate() {
    let cases = [
        "{{x | truncate: -1}}",
        "{{x | truncate: abc}}",
        "{{x | truncate: }}",
        "{{x | truncate : 2}}",
        "{{x | upper}}",
        "{{x |}}",
    ];
    for template in cases {
        let result = render(template, json!({ "x": "Ailu" }));
        assert_eq!(result.content, "Ailu", "{template}");
        assert!(result.diagnostics.is_empty(), "{template}");
    }
}

#[test]
fn render_warns_for_each_unresolved_variable_and_renders_it_empty() {
    let loc = Loc {
        line: 4,
        col: 2,
        file: "t.yaml".to_owned(),
    };
    let result = render_template(
        "[{{ a }}|{{b | truncate: 2}}|{{c}}]",
        &vars(json!({ "c": 1 })),
        &loc,
    );
    assert_eq!(result.content, "[||1]");
    assert_eq!(
        result.diagnostics,
        vec![
            Diagnostic {
                code: DiagnosticCode::UnresolvedVariable,
                message: "Variable 'a' is not resolved.".to_owned(),
                loc: loc.clone(),
                severity: Severity::Warning,
            },
            Diagnostic {
                code: DiagnosticCode::UnresolvedVariable,
                message: "Variable 'b' is not resolved.".to_owned(),
                loc,
                severity: Severity::Warning,
            },
        ]
    );
}

#[test]
fn render_renders_a_token_without_a_name_as_empty_without_a_warning() {
    let result = render("a{{ | truncate: 2 }}b", json!({ "": "x" }));
    assert_eq!(result.content, "ab");
    assert!(result.diagnostics.is_empty());
}

#[test]
fn detect_warns_once_per_undeclared_use_with_the_exact_diagnostic() {
    let loc = Loc {
        line: 2,
        col: 5,
        file: "p.yaml".to_owned(),
    };
    let diagnostics = detect_unresolved_template_variables(
        "{{ a }} {{b}} {{ b | truncate: 2 }} {{a|x}}",
        &["a".to_owned()],
        &loc,
    );
    let expected = Diagnostic {
        code: DiagnosticCode::UndeclaredTemplateVariable,
        message: "Variable 'b' is used but not declared in prompt variables.".to_owned(),
        loc,
        severity: Severity::Warning,
    };
    assert_eq!(diagnostics, vec![expected.clone(), expected]);
}

#[test]
fn detect_matches_declared_names_exactly_and_ignores_filters_and_empty_names() {
    let loc = Loc::start_of("p.yaml");
    let declared = ["a".to_owned(), "b".to_owned()];
    let all_declared = "{{a}} {{ b | truncate: 3 }} {{ a|x|y }} {{ | x }} plain {single}";
    assert!(detect_unresolved_template_variables(all_declared, &declared, &loc).is_empty());
    assert!(detect_unresolved_template_variables("", &[], &loc).is_empty());
    // Names are case sensitive.
    let diagnostics = detect_unresolved_template_variables("{{A}}", &["a".to_owned()], &loc);
    assert_eq!(diagnostics.len(), 1);
    assert!(diagnostics[0].message.contains("'A'"));
    // With nothing declared, every name is reported, in template order.
    let diagnostics = detect_unresolved_template_variables("{{x}} {{y}}", &[], &loc);
    let names: Vec<_> = diagnostics.iter().map(|d| d.message.as_str()).collect();
    assert_eq!(
        names,
        [
            "Variable 'x' is used but not declared in prompt variables.",
            "Variable 'y' is used but not declared in prompt variables."
        ]
    );
}

// ------------------------------------------------------------ transformers

#[test]
fn transform_prompt_carries_name_template_and_undeclared_warnings() {
    let ast = build_prompt_ast(
        &json!({ "name": "P", "template": "Hi {{who}} {{ok}}", "variables": ["ok"] }),
        "p.yaml",
    );
    let template = transform_prompt(&ast);
    assert_eq!(
        (template.name.as_str(), template.template.as_str()),
        ("P", "Hi {{who}} {{ok}}")
    );
    assert_eq!(template.diagnostics.len(), 1);
    assert_eq!(
        template.diagnostics[0].code,
        DiagnosticCode::UndeclaredTemplateVariable
    );
    assert_eq!(template.diagnostics[0].loc, ast.loc);
}

#[test]
fn transform_agent_maps_every_field_to_itself() {
    let ast: AgentAst = build_agent_ast(
        &json!({ "id": "a1", "description": "desc", "prompt": "pr", "tools": ["x", "y"] }),
        "a.yaml",
    );
    let config = transform_agent(&ast);
    assert_eq!(
        serde_json::to_value(&config).unwrap(),
        json!({ "id": "a1", "description": "desc", "prompt": "pr", "tools": ["x", "y"] })
    );
}

#[test]
fn transform_chain_keeps_step_order_ids_and_inputs() {
    let ast = build_chain_ast(
        &json!({ "id": "c", "steps": [
            { "agentId": "one", "input": { "k": "v" } }, { "agentId": "two" }, { "agentId": "three", "input": {} }
        ] }),
        "c.yaml",
    );
    assert_eq!(
        serde_json::to_value(transform_chain(&ast)).unwrap(),
        json!({ "id": "c", "steps": [
            { "agentId": "one", "input": { "k": "v" } },
            { "agentId": "two" },
            { "agentId": "three", "input": {} }
        ] })
    );
}

// ---------------------------------------------------------------- compiler

#[test]
fn detect_kind_honours_an_explicit_kind_over_the_keys() {
    assert_eq!(
        detect_kind(&json!({ "_kind": "prompt", "steps": [] })),
        DslKind::Prompt
    );
    assert_eq!(
        detect_kind(&json!({ "_kind": "agent", "template": "x" })),
        DslKind::Agent
    );
    assert_eq!(
        detect_kind(&json!({ "_kind": "agent", "steps": [] })),
        DslKind::Agent
    );
    assert_eq!(
        detect_kind(&json!({ "_kind": "chain", "template": "x" })),
        DslKind::Chain
    );
}

#[test]
fn detect_kind_falls_back_to_the_keys_for_an_unknown_or_non_string_kind() {
    assert_eq!(
        detect_kind(&json!({ "_kind": "nope", "steps": [] })),
        DslKind::Chain
    );
    assert_eq!(
        detect_kind(&json!({ "_kind": "nope", "template": "x" })),
        DslKind::Prompt
    );
    assert_eq!(
        detect_kind(&json!({ "_kind": 5, "steps": [] })),
        DslKind::Chain
    );
    assert_eq!(
        detect_kind(&json!({ "_kind": null, "template": "x" })),
        DslKind::Prompt
    );
}

#[test]
fn detect_kind_prefers_template_over_steps_and_defaults_to_agent() {
    assert_eq!(
        detect_kind(&json!({ "template": "x", "steps": [] })),
        DslKind::Prompt
    );
    assert_eq!(detect_kind(&json!({ "steps": [] })), DslKind::Chain);
    assert_eq!(detect_kind(&json!({})), DslKind::Agent);
    assert_eq!(detect_kind(&json!([1])), DslKind::Agent);
}

#[test]
fn compile_file_dispatches_agent_and_chain_documents() {
    let agent = compile_file("id: a\nprompt: p\ntools: [t]\n", "a.yaml").unwrap();
    let CompileOutput::Agent {
        result,
        diagnostics,
    } = agent
    else {
        panic!("expected an agent");
    };
    assert_eq!((result.id.as_str(), result.prompt.as_str()), ("a", "p"));
    assert_eq!(result.tools, vec!["t".to_owned()]);
    assert!(diagnostics.is_empty());

    let chain = compile_file("id: c\nsteps:\n  - agentId: a\n", "c.yaml").unwrap();
    let CompileOutput::Chain {
        result,
        diagnostics,
    } = chain
    else {
        panic!("expected a chain");
    };
    assert_eq!(result.id, "c");
    assert_eq!(result.steps[0].agent_id, "a");
    assert!(diagnostics.is_empty());

    // An explicit `_kind` selects the compiler, whatever keys are present.
    let explicit = compile_file(
        "_kind: agent\nid: a\nprompt: p\ntemplate: ignored\n",
        "a.yaml",
    );
    assert!(matches!(explicit, Ok(CompileOutput::Agent { .. })));
}

#[test]
fn compile_file_labels_validation_errors_with_the_given_file_for_every_kind() {
    let cases = [
        ("template: \"\"\n", "my.prompt.yaml"),
        ("id: \"\"\nsteps: []\n", "my.chain.yaml"),
        ("description: x\n", "my.agent.yaml"),
    ];
    for (yaml, file) in cases {
        let Err(DslError::DslValidation(diagnostics)) = compile_file(yaml, file) else {
            panic!("expected a validation error for {file}");
        };
        assert!(!diagnostics.is_empty());
        for diagnostic in diagnostics {
            assert_eq!(diagnostic.loc.file, file);
        }
    }
}

#[test]
fn yaml_entry_points_label_parse_errors_and_diagnostics_with_their_own_file() {
    let broken = "a: [";
    let Err(DslError::Parse(message)) = compile_prompt_yaml(broken) else {
        panic!("prompt")
    };
    assert!(message.starts_with("Invalid YAML in prompt.yaml: "));
    let Err(DslError::Parse(message)) = compile_agent_yaml(broken) else {
        panic!("agent")
    };
    assert!(message.starts_with("Invalid YAML in agent.yaml: "));
    let Err(DslError::Parse(message)) = compile_chain_yaml(broken) else {
        panic!("chain")
    };
    assert!(message.starts_with("Invalid YAML in chain.yaml: "));

    let Err(DslError::DslValidation(d)) = compile_prompt_yaml("variables: []\n") else {
        panic!()
    };
    assert!(d.iter().all(|d| d.loc.file == "prompt.yaml"));
    let Err(DslError::DslValidation(d)) = compile_agent_yaml("description: x\n") else {
        panic!()
    };
    assert!(d.iter().all(|d| d.loc.file == "agent.yaml"));
    let Err(DslError::DslValidation(d)) = compile_chain_yaml("steps: []\n") else {
        panic!()
    };
    assert!(d.iter().all(|d| d.loc.file == "chain.yaml"));
}

#[test]
fn compile_errors_render_their_message() {
    let parse = compile_file("a: [", "x.yaml").unwrap_err();
    let cause = serde_yaml::from_str::<Value>("a: [").unwrap_err();
    assert_eq!(
        parse.to_string(),
        format!("Invalid YAML in x.yaml: {cause}")
    );

    let validation = compile_prompt_yaml("variables: []\n").unwrap_err();
    assert_eq!(
        validation.to_string(),
        "DSL validation failed: Prompt name is required. (prompt.yaml:1:1); \
         Prompt template is required. (prompt.yaml:1:1)"
    );
    let single = compile_agent_yaml("id: a\n").unwrap_err();
    assert_eq!(
        single.to_string(),
        "DSL validation failed: Agent prompt reference is required. (agent.yaml:1:1)"
    );
}

#[test]
fn validation_failure_reports_every_error_of_the_document() {
    let Err(DslError::DslValidation(diagnostics)) =
        compile_chain_yaml("steps:\n  - agentId: ok\n  - input: {}\n  - agentId: \"\"\n")
    else {
        panic!("expected a validation error");
    };
    let codes: Vec<_> = diagnostics.iter().map(|d| d.code).collect();
    assert_eq!(
        codes,
        [
            DiagnosticCode::ChainIdRequired,
            DiagnosticCode::ChainStepAgentRequired,
            DiagnosticCode::ChainStepAgentRequired
        ]
    );
    assert!(diagnostics.iter().all(|d| d.severity == Severity::Error));
}

#[test]
fn prompt_warnings_ride_along_once_and_do_not_block_compilation() {
    let (result, diagnostics) =
        compile_prompt_yaml("name: P\ntemplate: \"{{a}} {{b}}\"\nvariables: [a]\n").unwrap();
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].severity, Severity::Warning);
    assert!(diagnostics[0].message.contains("'b'"));
    assert_eq!(result.diagnostics, diagnostics);

    let Ok(CompileOutput::Prompt { diagnostics, .. }) =
        compile_file("name: P\ntemplate: \"{{b}}\"\n", "p.yaml")
    else {
        panic!("expected a prompt");
    };
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].loc.file, "p.yaml");
}
