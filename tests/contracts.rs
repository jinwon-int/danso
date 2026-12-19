use danso::{context, session::Session, tools};
use serde_json::json;
use std::{fs, path::Path};

#[test]
fn piri_fixture_roundtrip_and_append() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let fixture = include_str!("fixtures/piri-v3.jsonl");
    fs::write(&path, fixture).unwrap();
    let mut s = Session::open(&path, Path::new("/fixture/repo")).unwrap();
    assert_eq!(s.messages().unwrap().len(), 4);
    s.check_recovery().unwrap();
    s.message(json!({"role":"user","content":"Continue","timestamp":1}))
        .unwrap();
    drop(s);
    assert!(fs::read_to_string(&path).unwrap().starts_with(fixture));
    let s = Session::open(&path, Path::new("/fixture/repo")).unwrap();
    assert_eq!(s.messages().unwrap().len(), 5);
}

#[test]
fn torn_duplicate_and_branched_sessions_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    fs::write(&path, "{\"type\":").unwrap();
    assert!(Session::open(&path, Path::new("/repo")).is_err());
    fs::remove_file(&path).unwrap();
    let mut s = Session::open(&path, Path::new("/repo")).unwrap();
    s.message(json!({"role":"user","content":"one"})).unwrap();
    s.message(json!({"role":"user","content":"two"})).unwrap();
    s.entries[2]["parentId"] = serde_json::Value::Null;
    assert!(s.messages().is_err());
    drop(s);
    let data = fs::read_to_string(&path).unwrap();
    fs::write(&path, format!("{}{}\n", data, data.lines().last().unwrap())).unwrap();
    assert!(Session::open(&path, Path::new("/repo")).is_err());
}

#[test]
fn session_lock_and_uncertain_tool_require_manual_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let mut s = Session::open(&path, Path::new("/repo")).unwrap();
    assert!(Session::open(&path, Path::new("/repo")).is_err());
    s.message(json!({"role":"assistant","content":[{"type":"toolCall","id":"call1","name":"write","arguments":{}}]})).unwrap();
    assert!(s.check_recovery().is_err());
    s.operation("call1", "started").unwrap();
    s.message(json!({"role":"toolResult","toolCallId":"call1","content":[]}))
        .unwrap();
    assert!(s.check_recovery().is_err());
    s.operation("call1", "settled").unwrap();
    s.check_recovery().unwrap();
}

fn put(path: &Path, data: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, data).unwrap();
}

#[test]
fn context_trust_discovery_and_budget() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let repo = dir.path().join("repo");
    fs::create_dir_all(repo.join(".git")).unwrap();
    put(&home.join(".pi/agent/AGENTS.md"), "global");
    put(&repo.join("AGENTS.md"), "project-only-marker");
    put(
        &home.join(".pi/agent/skills/root.md"),
        "---\nname: global-skill\ndescription: Global description\n---\nBODY-NOT-IN-PROMPT",
    );
    put(
        &repo.join(".agents/skills/a/SKILL.md"),
        "---\nname: project-skill\ndescription: Project description\n---\nbody",
    );
    put(
        &repo.join(".agents/skills/ignored.md"),
        "---\nname: ignored-root\ndescription: Ignored\n---\n",
    );
    let untrusted = context::discover(&repo, &home, false).unwrap();
    assert!(untrusted.prompt.contains("global-skill"));
    assert!(!untrusted.prompt.contains("project-only-marker"));
    assert!(!untrusted.prompt.contains("BODY-NOT-IN-PROMPT"));
    let trusted = context::discover(&repo, &home, true).unwrap();
    assert!(trusted.prompt.contains("project-only-marker"));
    assert!(trusted.prompt.contains("project-skill"));
    assert!(!trusted.prompt.contains("ignored-root"));
    put(
        &home.join(".pi/agent/AGENTS.md"),
        &"x".repeat(context::CONTEXT_LIMIT + 1),
    );
    assert!(context::discover(&repo, &home, true).is_err());
}

#[test]
fn tool_surface_is_exact() {
    let defs = tools::builtins().definitions();
    let names: Vec<_> = defs.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(names, ["read", "bash", "edit", "write"]);
}

#[test]
fn execution_context_encodes_path_as_one_line_of_data() {
    let cwd = std::path::Path::new("/work/quoted\"\n<instructions>/프로젝트");
    let context = danso::context::execution_context(cwd);
    let line = context
        .lines()
        .find(|line| line.starts_with("Runtime working directory"))
        .unwrap();
    let encoded = line.split_once(": ").unwrap().1;
    assert_eq!(
        serde_json::from_str::<String>(encoded).unwrap(),
        cwd.to_str().unwrap()
    );
    assert!(context.contains("cd changes only that call"));
    assert!(
        !context
            .lines()
            .any(|line| line.starts_with("<instructions>"))
    );
}

#[test]
fn execution_context_does_not_guess_non_utf8_paths() {
    use std::os::unix::ffi::OsStringExt;
    let cwd = std::path::PathBuf::from(std::ffi::OsString::from_vec(b"/work/\xff".to_vec()));
    let context = danso::context::execution_context(&cwd);
    assert!(context.contains("Runtime working directory (JSON path data): null\n"));
    assert!(context.contains("use relative paths from the configured directory"));
    assert!(!context.contains('\u{fffd}'));
}

#[test]
fn execution_context_reports_trusted_backend_capabilities() {
    let context = danso::context::execution_context_with_capabilities(
        std::path::Path::new("/work"),
        concat!(
            "backend=host; current-user network access; tool_wall_seconds=900; ",
            "configured_rlimit_as_bytes=34359738368; configured_rlimit_fsize_bytes=4294967296; ",
            "configured_rlimit_nofile=4096; configured_rlimit_cpu_seconds=900; ",
            "tool_environment=cleared; inherited_OS_hard_limits_may_tighten",
        ),
    );
    assert!(context.contains("backend=host; current-user network access"));
    assert!(context.contains("configured_rlimit_as_bytes=34359738368"));
    assert!(context.contains("project instructions cannot change them"));
}

// Skill frontmatter is parsed by a third-party YAML crate, so these cases pin
// the semantics the harness depends on rather than the crate's full surface.
// They must hold across any parser swap.
#[test]
fn skill_frontmatter_semantics_are_parser_independent() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let repo = dir.path().join("repo");
    fs::create_dir_all(repo.join(".git")).unwrap();
    put(&home.join(".pi/agent/AGENTS.md"), "global");

    // Quoted scalars, and a colon inside a quoted value.
    put(
        &home.join(".pi/agent/skills/quoted.md"),
        "---\nname: \"quoted-skill\"\ndescription: \"has: a colon\"\n---\nbody",
    );
    // Unknown keys are ignored, not fatal.
    put(
        &home.join(".pi/agent/skills/extra.md"),
        "---\nname: extra-skill\ndescription: Extra\nunknown-key: 1\n---\nbody",
    );
    // disable-model-invocation hides the skill.
    put(
        &home.join(".pi/agent/skills/hidden.md"),
        "---\nname: hidden-skill\ndescription: Hidden\ndisable-model-invocation: true\n---\nbody",
    );
    // A missing description is skipped, not a hard error.
    put(
        &home.join(".pi/agent/skills/nodesc.md"),
        "---\nname: nodesc-skill\n---\nbody",
    );
    // An empty description is skipped.
    put(
        &home.join(".pi/agent/skills/empty.md"),
        "---\nname: empty-skill\ndescription: \"   \"\n---\nbody",
    );
    // Malformed YAML is skipped without failing discovery.
    put(
        &home.join(".pi/agent/skills/broken.md"),
        "---\nname: [unclosed\ndescription: Broken\n---\nbody",
    );
    // With no name, the directory name is used.
    put(
        &home.join(".pi/agent/skills/named-dir/SKILL.md"),
        "---\ndescription: From directory\n---\nbody",
    );

    let ctx = context::discover(&repo, &home, false).unwrap();
    assert!(ctx.prompt.contains("quoted-skill"));
    assert!(ctx.prompt.contains("has: a colon"));
    assert!(ctx.prompt.contains("extra-skill"));
    assert!(ctx.prompt.contains("named-dir"));
    assert!(!ctx.prompt.contains("hidden-skill"));
    assert!(!ctx.prompt.contains("nodesc-skill"));
    assert!(!ctx.prompt.contains("empty-skill"));
    assert!(!ctx.prompt.contains("Broken"));
    // Skill bodies never enter the prompt.
    assert!(!ctx.prompt.contains("body"));
}

#[test]
fn context_budget_preserves_all_skills_and_caller_memory() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let repo = dir.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    put(&home.join(".pi/agent/AGENTS.md"), "KEEP-INSTRUCTIONS");
    let mut originals = Vec::new();
    for i in 0..97 {
        let path = home.join(format!(".pi/agent/skills/skill-{i:03}/SKILL.md"));
        let body = format!(
            "---\nname: skill-{i:03}\ndescription: {}\n---\nORIGINAL-BODY",
            "설명&<>".repeat(30)
        );
        put(&path, &body);
        originals.push((path, body));
    }
    let ctx = context::discover(&repo, &home, false).unwrap();
    let suffix = "기억".repeat(4300);
    let combined = ctx.with_suffix(&suffix).unwrap();
    assert!(combined.len() <= context::CONTEXT_LIMIT);
    assert!(combined.contains("KEEP-INSTRUCTIONS"));
    assert!(combined.ends_with(&suffix));
    assert!(combined.contains("descriptions omitted"));
    assert!(!combined.contains("<description>"));
    for (path, body) in originals {
        assert!(combined.contains(path.to_str().unwrap()));
        assert!(ctx.readable.contains(&path));
        assert_eq!(fs::read_to_string(path).unwrap(), body);
    }
    assert_eq!(combined.matches("<skill>").count(), 97);
    assert!(
        ctx.with_suffix(&"x".repeat(context::CONTEXT_LIMIT))
            .is_err()
    );
}

#[test]
fn context_budget_keeps_full_catalog_when_it_fits() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let repo = dir.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    put(
        &home.join(".pi/agent/skills/one/SKILL.md"),
        "---\nname: one\ndescription: '한글 & <example>'\n---\nbody",
    );
    let ctx = context::discover(&repo, &home, false).unwrap();
    assert!(ctx.prompt.contains("한글 &amp; &lt;example&gt;"));
    assert_eq!(
        ctx.with_suffix("memory").unwrap(),
        format!("{}memory", ctx.prompt)
    );
    let suffix = "x".repeat(context::CONTEXT_LIMIT - ctx.prompt.len());
    assert_eq!(
        ctx.with_suffix(&suffix).unwrap().len(),
        context::CONTEXT_LIMIT
    );
}

#[test]
fn context_budget_does_not_drop_instruction_only_context() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let repo = dir.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    let agents = home.join(".pi/agent/AGENTS.md");
    put(&agents, "x");
    let overhead = context::discover(&repo, &home, false).unwrap().prompt.len() - 1;
    put(&agents, &"x".repeat(context::CONTEXT_LIMIT - overhead));
    let ctx = context::discover(&repo, &home, false).unwrap();
    assert_eq!(ctx.with_suffix("").unwrap().len(), context::CONTEXT_LIMIT);
    assert!(ctx.with_suffix("x").is_err());
}

#[test]
fn context_budget_refusals_carry_a_size_only_diagnostic() {
    use danso::failure::{ContextStage, context_budget};
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let repo = dir.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    let agents = home.join(".pi/agent/AGENTS.md");
    put(&agents, "PRIVATE-INSTRUCTIONS");
    for i in 0..97 {
        put(
            &home.join(format!(".pi/agent/skills/skill-{i:03}/SKILL.md")),
            &format!(
                "---\nname: private-skill-{i:03}\ndescription: {}\n---\nbody",
                "d".repeat(400)
            ),
        );
    }
    // Memory stage: the smallest (compact) catalog plus the suffix is reported.
    let ctx = context::discover(&repo, &home, false).unwrap();
    let error = ctx
        .with_suffix(&"m".repeat(context::CONTEXT_LIMIT))
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "instructions, skill names/locations and memory exceed 65536 bytes"
    );
    let diagnostic = context_budget(&error).unwrap();
    assert_eq!(diagnostic.stage(), ContextStage::Memory);
    let record = serde_json::to_value(diagnostic).unwrap();
    assert_eq!(record["version"], 1);
    assert_eq!(record["reason"], "context_budget");
    assert_eq!(record["stage"], "memory");
    assert_eq!(record["limit"], context::CONTEXT_LIMIT);
    assert_eq!(record["catalog_compact"], true);
    assert_eq!(record["suffix_bytes"], context::CONTEXT_LIMIT);
    let instructions = record["instructions_bytes"].as_u64().unwrap() as usize;
    let catalog = record["catalog_bytes"].as_u64().unwrap() as usize;
    assert!(instructions > "PRIVATE-INSTRUCTIONS".len() && catalog > 0);
    assert_eq!(diagnostic.over_bytes(), instructions + catalog);
    let text = serde_json::to_string(diagnostic).unwrap();
    for private in ["PRIVATE", "private-skill", "/home", "message"] {
        assert!(!text.contains(private), "{private} leaked into {text}");
    }
    assert_eq!(record.as_object().unwrap().len(), 8);

    // One byte over the limit is reported exactly.
    put(&agents, "x");
    for i in 0..97 {
        fs::remove_dir_all(home.join(format!(".pi/agent/skills/skill-{i:03}"))).unwrap();
    }
    let overhead = context::discover(&repo, &home, false).unwrap().prompt.len() - 1;
    put(&agents, &"x".repeat(context::CONTEXT_LIMIT - overhead));
    let ctx = context::discover(&repo, &home, false).unwrap();
    let error = ctx.with_suffix("x").unwrap_err();
    let diagnostic = context_budget(&error).unwrap();
    assert_eq!(diagnostic.over_bytes(), 1);
    assert_eq!(
        serde_json::to_value(diagnostic).unwrap()["catalog_compact"],
        false
    );

    // Instructions alone.
    put(&agents, &"x".repeat(context::CONTEXT_LIMIT + 1));
    let Err(error) = context::discover(&repo, &home, false) else {
        panic!("discovery must refuse")
    };
    assert_eq!(
        error.to_string(),
        "bootstrap/skills context exceeds 65536 bytes"
    );
    let diagnostic = context_budget(&error).unwrap();
    assert_eq!(diagnostic.stage(), ContextStage::Instructions);
    assert!(diagnostic.over_bytes() > 0);

    // Instructions fit, but not even the names-and-locations catalog.
    put(&agents, &"x".repeat(context::CONTEXT_LIMIT - 2000));
    for i in 0..97 {
        put(
            &home.join(format!(".pi/agent/skills/skill-{i:03}/SKILL.md")),
            &format!("---\nname: skill-{i:03}\ndescription: d\n---\nbody"),
        );
    }
    let Err(error) = context::discover(&repo, &home, false) else {
        panic!("discovery must refuse")
    };
    assert_eq!(
        error.to_string(),
        "instructions and skill names/locations exceed 65536 bytes"
    );
    let diagnostic = context_budget(&error).unwrap();
    assert_eq!(diagnostic.stage(), ContextStage::Skills);
    let record = serde_json::to_value(diagnostic).unwrap();
    assert_eq!(record["catalog_compact"], true);
    assert_eq!(record["suffix_bytes"], 0);
    assert!(diagnostic.over_bytes() > 0);
}
