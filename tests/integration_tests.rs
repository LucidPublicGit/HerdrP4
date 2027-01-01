use p4_herdr_sidecar::cli::changelist::claim_cl_core;
use p4_herdr_sidecar::cli::init_env::evaluate_env;
use p4_herdr_sidecar::cli::locks::{check_locks_core, reconcile_preview_core};
use p4_herdr_sidecar::cli::policy::evaluate_guard;
use p4_herdr_sidecar::config::{default_ignore_patterns, path_is_under, PolicyConfig};
use p4_herdr_sidecar::p4::models::CommandTier;
use p4_herdr_sidecar::p4::ztag::{
    parse_created_cl_number, parse_ztag_auto, records_to_opened_files, records_to_pending_cls,
    records_to_reconcile_items, records_to_shelved_files,
};
use p4_herdr_sidecar::p4::{classify_p4_command, MockP4Runner};
use p4_herdr_sidecar::store::{Store, WorkspaceRecord};
use std::fs;
use tempfile::tempdir;

const FIXTURE_OPENED_ALL: &str = include_str!("fixtures/opened_all.ztag.txt");
const FIXTURE_CHANGES: &str = include_str!("fixtures/changes_pending.ztag.txt");
const FIXTURE_RECONCILE: &str = include_str!("fixtures/reconcile_dryrun.ztag.txt");
const FIXTURE_FSTAT_MJ: &str = include_str!("fixtures/fstat_mj_ztag.jsonl");
const FIXTURE_DESCRIBE_SHELVED: &str = include_str!("fixtures/describe_shelved.ztag.txt");

fn make_ws(id: &str, name: &str, root: &str, client: &str, role: &str) -> WorkspaceRecord {
    WorkspaceRecord {
        id: id.into(),
        name: name.into(),
        root_path: root.into(),
        p4client: client.into(),
        p4port: "localhost:1666".into(),
        p4user: "alex".into(),
        stream_or_depot: "//Game/main".into(),
        role: role.into(),
        updated_at: "2026-12-31T00:00:00Z".into(),
    }
}

#[test]
fn test_parse_plain_ztag_and_multiline_desc() {
    let recs = parse_ztag_auto(FIXTURE_CHANGES);
    let cls = records_to_pending_cls(&recs);
    assert_eq!(cls.len(), 2);
    assert_eq!(cls[0].change, 101);
    assert!(cls[0].description.contains("Add dash ability"));
    assert!(cls[0].description.contains("stamina drain tuning"));
    assert_eq!(cls[1].change, 102);
    assert_eq!(cls[1].client, "dev_game_agent_weapons");
}

#[test]
fn test_parse_mj_ztag_fstat_with_locks_and_other_opens() {
    let recs = parse_ztag_auto(FIXTURE_FSTAT_MJ);
    // Benign severity=2 info envelope is filtered out; 2 real records remain
    assert_eq!(recs.len(), 2);
    let files = records_to_opened_files(&recs);
    assert_eq!(files.len(), 2);

    assert_eq!(files[0].depot_file, "//Game/main/Source/Weapons/Weapon.cpp");
    assert_eq!(files[0].other_opens.len(), 1);
    assert_eq!(files[0].other_opens[0].user_at_client, "alex@dev_game_agent_weapons");
    assert!(!files[0].exclusive);

    assert_eq!(files[1].depot_file, "//Game/main/Content/Maps/Arena.umap");
    assert!(files[1].exclusive);
    assert!(files[1].other_lock);
}

#[test]
fn test_parse_shelved_describe_fixture() {
    let recs = parse_ztag_auto(FIXTURE_DESCRIBE_SHELVED);
    let shelved = records_to_shelved_files(&recs);
    assert_eq!(shelved.len(), 2);
    assert_eq!(shelved[0].cl_number, 103);
    assert_eq!(shelved[0].depot_file, "//Game/main/Content/Maps/Arena.umap");
    assert_eq!(shelved[1].depot_file, "//Game/main/Config/DefaultLighting.ini");
}

#[test]
fn test_reconcile_preview_filters_generated_artifacts_without_mutation() {
    let ws = make_ws(
        "ws-combat",
        "agent-combat",
        "/tmp/ws-combat",
        "dev_game_agent_combat",
        "worker",
    );
    let runner = MockP4Runner::default().with_response("reconcile -n ...", FIXTURE_RECONCILE);
    let report = reconcile_preview_core(&runner, &ws, &[], &default_ignore_patterns()).unwrap();

    assert!(report.dry_run);
    assert_eq!(report.total_raw, 5);
    assert_eq!(report.actionable.len(), 2);
    assert_eq!(report.ignored.len(), 3);

    let actionable_paths: Vec<&str> = report
        .actionable
        .iter()
        .map(|i| i.depot_file.as_str())
        .collect();
    assert!(actionable_paths.contains(&"//Game/main/Source/Player/DashAbility.cpp"));
    assert!(actionable_paths.contains(&"//Game/main/Source/Player/PlayerCharacter.h"));

    let ignored_paths: Vec<&str> = report.ignored.iter().map(|i| i.depot_file.as_str()).collect();
    assert!(ignored_paths.contains(&"//Game/main/Intermediate/Build/Win64/Game.obj"));
    assert!(ignored_paths.contains(&"//Game/main/Binaries/Win64/GameEditor.pdb"));
    assert!(ignored_paths.contains(&"//Game/main/Saved/Logs/Game.log"));
}

#[test]
fn test_claim_cl_is_idempotent_per_workspace_and_task() {
    let store = Store::open_in_memory().unwrap();
    let ws = make_ws(
        "ws-combat",
        "agent-combat",
        "/tmp/ws-combat",
        "dev_game_agent_combat",
        "worker",
    );
    store.upsert_workspace(&ws).unwrap();

    let runner = MockP4Runner::default()
        .with_response("change -i", "Change 205 created.\n")
        .with_response(
            "changes -s pending -c dev_game_agent_combat -l",
            "... change 205\n... client dev_game_agent_combat\n... user alex\n... status pending\n... desc [px:feat-dash] work\n",
        );

    let first = claim_cl_core(
        &store,
        &runner,
        &ws,
        "feat-dash",
        Some("Add dash movement"),
        Some("herdr:t1"),
        Some("claude-code"),
        false,
    )
    .unwrap();
    assert!(first.created);
    assert_eq!(first.cl_number, 205);

    // Re-running with the same task key reuses CL #205 without creating a second CL
    let second = claim_cl_core(
        &store,
        &runner,
        &ws,
        "feat-dash",
        Some("Add dash movement"),
        Some("herdr:t1"),
        Some("claude-code"),
        false,
    )
    .unwrap();
    assert!(!second.created);
    assert_eq!(second.cl_number, 205);

    let cls = store.list_changelists(Some("ws-combat")).unwrap();
    assert_eq!(cls.len(), 1);
    assert_eq!(cls[0].cl_number, 205);
}

#[test]
fn test_check_locks_detects_server_locks_and_local_workspace_overlaps() {
    let store = Store::open_in_memory().unwrap();
    let ws_combat = make_ws(
        "ws-combat",
        "agent-combat",
        "/tmp/ws-combat",
        "dev_game_agent_combat",
        "worker",
    );
    let ws_weapons = make_ws(
        "ws-weapons",
        "agent-weapons",
        "/tmp/ws-weapons",
        "dev_game_agent_weapons",
        "worker",
    );
    store.upsert_workspace(&ws_combat).unwrap();
    store.upsert_workspace(&ws_weapons).unwrap();

    // Seed local opened cache for ws-weapons
    let opened_recs = records_to_opened_files(&parse_ztag_auto(FIXTURE_OPENED_ALL));
    let weapons_files: Vec<_> = opened_recs
        .into_iter()
        .filter(|f| f.client == "dev_game_agent_weapons")
        .collect();
    store
        .replace_opened_files_for_client("dev_game_agent_weapons", &weapons_files)
        .unwrap();

    let runner = MockP4Runner::default()
        .with_response("opened", FIXTURE_OPENED_ALL)
        .with_response("fstat", FIXTURE_FSTAT_MJ)
        .with_response("changes", "")
        .with_response("describe", "");

    let paths = vec![
        "//Game/main/Source/Weapons/Weapon.cpp".to_string(),
        "//Game/main/Content/Maps/Arena.umap".to_string(),
    ];
    let report = check_locks_core(&store, &runner, &ws_combat, &paths, false).unwrap();

    assert!(!report.clean);
    assert!(
        report
            .collisions
            .iter()
            .any(|c| c.depot_path == "//Game/main/Source/Weapons/Weapon.cpp"
                && c.conflict_type == "local_workspace_overlap"),
        "expected local workspace overlap on Weapon.cpp, got: {:?}",
        report.collisions
    );
    assert!(
        report
            .collisions
            .iter()
            .any(|c| c.depot_path == "//Game/main/Content/Maps/Arena.umap"
                && c.conflict_type == "exclusive_lock"),
        "expected exclusive_lock on Arena.umap, got: {:?}",
        report.collisions
    );

    // Overlap events persisted in SQLite
    let events = store.list_active_overlaps().unwrap();
    assert!(events.len() >= 2);
}

#[test]
fn test_env_validation_detects_root_mismatch_and_p4config_drift() {
    let dir = tempdir().unwrap();
    let ws_root = dir.path().join("ws-combat");
    let outside = dir.path().join("other-folder");
    fs::create_dir_all(&ws_root).unwrap();
    fs::create_dir_all(&outside).unwrap();

    // Write a drifting .p4config inside ws_root
    fs::write(
        ws_root.join(".p4config"),
        "P4CLIENT=wrong_client\nP4PORT=localhost:1666\n",
    )
    .unwrap();

    let store = Store::open_in_memory().unwrap();
    let ws = make_ws(
        "ws-combat",
        "agent-combat",
        &ws_root.to_string_lossy(),
        "dev_game_agent_combat",
        "worker",
    );
    store.upsert_workspace(&ws).unwrap();

    // 1. Inside ws_root -> catches .p4config drift
    let rep_drift = evaluate_env(&store, None, &ws_root, None, false, "p4-mcp-server").unwrap();
    assert!(!rep_drift.ok);
    assert!(rep_drift
        .issues
        .iter()
        .any(|i| i.code == "P4CONFIG_CLIENT_DRIFT"));

    // 2. Outside ws_root with explicit workspace override -> catches ROOT_MISMATCH
    let rep_root =
        evaluate_env(&store, None, &outside, Some("ws-combat"), false, "p4-mcp-server").unwrap();
    assert!(!rep_root.ok);
    assert!(rep_root.issues.iter().any(|i| i.code == "ROOT_MISMATCH"));

    // 3. Fix .p4config -> passes cleanly!
    fs::write(
        ws_root.join(".p4config"),
        "P4CLIENT=dev_game_agent_combat\nP4PORT=localhost:1666\n",
    )
    .unwrap();
    let rep_ok = evaluate_env(&store, None, &ws_root, None, false, "p4-mcp-server").unwrap();
    assert!(rep_ok.ok, "expected clean env check, issues={:?}", rep_ok.issues);
}

#[test]
fn test_windows_path_comparison_case_insensitive_and_slashes() {
    assert!(path_is_under(
        r"c:\workspaces\game\agent-combat\Source\Player",
        r"C:\Workspaces\Game\agent-combat"
    ));
    assert!(path_is_under(
        "C:/Workspaces/Game/agent-combat/Source/Player",
        r"C:\Workspaces\Game\agent-combat\"
    ));
    assert!(!path_is_under(
        r"C:\Workspaces\Game\agent-combat-2\Source",
        r"C:\Workspaces\Game\agent-combat"
    ));
}

#[test]
fn test_policy_guard_and_one_shot_human_approval_flow() {
    let store = Store::open_in_memory().unwrap();
    let policy = PolicyConfig::default();

    // Read & dry-run commands pass immediately
    let d_read = evaluate_guard(
        &store,
        &policy,
        Some("ws-combat"),
        &["opened".into(), "-a".into()],
        "claude-code",
    )
    .unwrap();
    assert!(d_read.allowed);
    assert_eq!(d_read.tier, CommandTier::Read);

    let d_dry = evaluate_guard(
        &store,
        &policy,
        Some("ws-combat"),
        &["reconcile".into(), "-n".into(), "...".into()],
        "claude-code",
    )
    .unwrap();
    assert!(d_dry.allowed);
    assert_eq!(d_dry.tier, CommandTier::DryRun);

    // `p4 submit` is human-gated and creates an approval request
    let d_submit = evaluate_guard(
        &store,
        &policy,
        Some("ws-combat"),
        &["submit".into(), "-c".into(), "101".into()],
        "claude-code",
    )
    .unwrap();
    assert!(!d_submit.allowed);
    assert_eq!(d_submit.decision, "pending_approval");
    let app_id = d_submit.approval_id.clone().expect("approval ID expected");

    // Human approves once
    assert!(store.decide_approval(&app_id, true, Some("LGTM")).unwrap());

    // Re-running identical `p4 submit -c 101` consumes the one-shot approval and allows
    let d_submit_approved = evaluate_guard(
        &store,
        &policy,
        Some("ws-combat"),
        &["submit".into(), "-c".into(), "101".into()],
        "claude-code",
    )
    .unwrap();
    assert!(d_submit_approved.allowed);

    // A third call requires a fresh approval (one-shot semantics!)
    let d_submit_again = evaluate_guard(
        &store,
        &policy,
        Some("ws-combat"),
        &["submit".into(), "-c".into(), "101".into()],
        "claude-code",
    )
    .unwrap();
    assert!(!d_submit_again.allowed);

    // Hard-blocked admin command is rejected without an approval ID
    let d_oblit = evaluate_guard(
        &store,
        &policy,
        Some("ws-combat"),
        &["obliterate".into(), "//Game/...".into()],
        "claude-code",
    )
    .unwrap();
    assert!(!d_oblit.allowed);
    assert_eq!(d_oblit.decision, "block");
    assert!(d_oblit.approval_id.is_none());

    // Verify hash-chained audit trail recorded every decision
    let audit = store.list_audit_events(20).unwrap();
    assert!(audit.len() >= 6);
    assert_ne!(audit[0].event_hash, audit[1].event_hash);
}

#[test]
fn test_helpers_command_classification_and_cl_parse() {
    assert_eq!(parse_created_cl_number("Change 4219 created.\n"), Some(4219));
    let (sub, tier) = classify_p4_command(&["-c".into(), "ws1".into(), "sync".into(), "-n".into()]);
    assert_eq!(sub, "sync");
    assert_eq!(tier, CommandTier::DryRun);
    let (_, tier_sync) = classify_p4_command(&["sync".into()]);
    assert_eq!(tier_sync, CommandTier::HumanGated);

    let recs = parse_ztag_auto(FIXTURE_RECONCILE);
    let items = records_to_reconcile_items(&recs);
    assert_eq!(items.len(), 5);
}

#[test]
fn test_dashboard_html_escapes_untrusted_herdr_and_task_fields() {
    use p4_herdr_sidecar::store::{ChangelistRecord, SessionRecord};
    use p4_herdr_sidecar::ui::{collect_dashboard_snapshot, render_dashboard_html};

    let store = Store::open_in_memory().unwrap();
    let ws = make_ws("ws-xss", "xss-test", "/tmp/ws-xss", "dev_xss", "worker");
    store.upsert_workspace(&ws).unwrap();
    store
        .upsert_session(&SessionRecord {
            session_id: "sess-1".into(),
            herdr_ref: Some("<script>alert(1)</script>".into()),
            workspace_id: "ws-xss".into(),
            agent_name: "agent".into(),
            task_key: Some("<img src=x onerror=alert(2)>".into()),
            state: "active".into(),
            active_cl: Some(99),
            started_at: "2026-12-31T00:00:00Z".into(),
            last_seen_at: "2026-12-31T00:00:00Z".into(),
        })
        .unwrap();
    store
        .upsert_changelist(&ChangelistRecord {
            cl_number: 99,
            workspace_id: "ws-xss".into(),
            session_id: Some("sess-1".into()),
            task_key: Some("<img src=x onerror=alert(2)>".into()),
            status: "pending".into(),
            description: "<b>desc</b>".into(),
            shelved: false,
            shelved_count: 0,
            opened_count: 0,
            updated_at: "2026-12-31T00:00:00Z".into(),
        })
        .unwrap();

    let snap = collect_dashboard_snapshot(&store).unwrap();
    let html = render_dashboard_html(&snap, None, None);
    assert!(!html.contains("<script>alert(1)</script>"));
    assert!(!html.contains("<img src=x onerror=alert(2)>"));
    assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    assert!(html.contains("&lt;img src=x onerror=alert(2)&gt;"));
}
