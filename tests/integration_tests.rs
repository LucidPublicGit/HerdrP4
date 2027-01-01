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
            kind: String::new(),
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

#[test]
fn test_px_tree_multi_workspace_hierarchy_with_default_cl_overlaps_and_stats() {
    use p4_herdr_sidecar::cli::inspect::build_tree_report;
    use p4_herdr_sidecar::p4::models::OpenedFile;
    use p4_herdr_sidecar::store::ChangelistRecord;

    let dir = tempdir().unwrap();
    let root_combat = dir.path().join("agent-combat");
    let root_weapons = dir.path().join("agent-weapons");
    let root_review = dir.path().join("review-lead");
    fs::create_dir_all(root_combat.join("Game/Source/Player")).unwrap();
    fs::create_dir_all(&root_weapons).unwrap();
    fs::create_dir_all(&root_review).unwrap();

    let added_file = root_combat.join("Game/Source/Player/DashAbility.cpp");
    fs::write(&added_file, "void Dash() {\n    // burst\n}\n").unwrap();

    let store = Store::open_in_memory().unwrap();
    let ws_combat = make_ws(
        "ws-combat",
        "agent-combat",
        &root_combat.to_string_lossy(),
        "dev_combat",
        "worker",
    );
    let ws_weapons = make_ws(
        "ws-weapons",
        "agent-weapons",
        &root_weapons.to_string_lossy(),
        "dev_weapons",
        "worker",
    );
    let ws_review = make_ws(
        "ws-review",
        "review-lead",
        &root_review.to_string_lossy(),
        "dev_review",
        "reviewer",
    );
    store.upsert_workspace(&ws_combat).unwrap();
    store.upsert_workspace(&ws_weapons).unwrap();
    store.upsert_workspace(&ws_review).unwrap();

    store
        .upsert_changelist(&ChangelistRecord {
            cl_number: 10,
            workspace_id: "ws-combat".into(),
            session_id: None,
            task_key: Some("feat-dash".into()),
            kind: String::new(),
            status: "pending".into(),
            description: "Dash ability".into(),
            shelved: true,
            shelved_count: 2,
            opened_count: 2,
            updated_at: "2026-12-31T00:00:00Z".into(),
        })
        .unwrap();
    store
        .upsert_changelist(&ChangelistRecord {
            cl_number: 11,
            workspace_id: "ws-weapons".into(),
            session_id: None,
            task_key: None,
            kind: String::new(),
            status: "pending".into(),
            description: "Weapon reload".into(),
            shelved: false,
            shelved_count: 0,
            opened_count: 1,
            updated_at: "2026-12-31T00:00:00Z".into(),
        })
        .unwrap();

    store
        .replace_opened_files_for_client(
            "dev_combat",
            &[
                OpenedFile {
                    depot_file: "//depot/Game/Source/Weapons/Weapon.cpp".into(),
                    client_file: Some("//dev_combat/Game/Source/Weapons/Weapon.cpp".into()),
                    local_path: Some(root_combat.join("Game/Source/Weapons/Weapon.cpp").to_string_lossy().into()),
                    rev: Some(1),
                    have_rev: Some(1),
                    head_rev: Some(1),
                    action: "edit".into(),
                    change: "10".into(),
                    file_type: "text".into(),
                    user: "alex".into(),
                    client: "dev_combat".into(),
                    our_lock: false,
                    other_lock: false,
                    exclusive: false,
                    unresolved: false,
                    other_opens: vec![],
                },
                OpenedFile {
                    depot_file: "//depot/Game/Source/Player/DashAbility.cpp".into(),
                    client_file: Some("//dev_combat/Game/Source/Player/DashAbility.cpp".into()),
                    local_path: Some(added_file.to_string_lossy().into()),
                    rev: None,
                    have_rev: None,
                    head_rev: None,
                    action: "add".into(),
                    change: "10".into(),
                    file_type: "text".into(),
                    user: "alex".into(),
                    client: "dev_combat".into(),
                    our_lock: false,
                    other_lock: false,
                    exclusive: false,
                    unresolved: false,
                    other_opens: vec![],
                },
                OpenedFile {
                    depot_file: "//depot/Game/Config/Unclaimed.ini".into(),
                    client_file: Some("//dev_combat/Game/Config/Unclaimed.ini".into()),
                    local_path: None,
                    rev: Some(1),
                    have_rev: Some(1),
                    head_rev: Some(2),
                    action: "edit".into(),
                    change: "default".into(),
                    file_type: "text".into(),
                    user: "alex".into(),
                    client: "dev_combat".into(),
                    our_lock: false,
                    other_lock: false,
                    exclusive: false,
                    unresolved: true,
                    other_opens: vec![],
                },
            ],
        )
        .unwrap();

    store
        .replace_opened_files_for_client(
            "dev_weapons",
            &[OpenedFile {
                depot_file: "//depot/Game/Source/Weapons/Weapon.cpp".into(),
                client_file: Some("//dev_weapons/Game/Source/Weapons/Weapon.cpp".into()),
                local_path: None,
                rev: Some(1),
                have_rev: Some(1),
                head_rev: Some(1),
                action: "edit".into(),
                change: "11".into(),
                file_type: "text".into(),
                user: "alex".into(),
                client: "dev_weapons".into(),
                our_lock: false,
                other_lock: false,
                exclusive: false,
                unresolved: false,
                other_opens: vec![],
            }],
        )
        .unwrap();

    store
        .replace_opened_files_for_client(
            "dev_review",
            &[OpenedFile {
                depot_file: "//depot/Game/Source/Weapons/Weapon.cpp".into(),
                client_file: Some("//dev_review/Game/Source/Weapons/Weapon.cpp".into()),
                local_path: None,
                rev: Some(1),
                have_rev: Some(1),
                head_rev: Some(1),
                action: "edit".into(),
                change: "default".into(),
                file_type: "text".into(),
                user: "alex".into(),
                client: "dev_review".into(),
                our_lock: false,
                other_lock: false,
                exclusive: false,
                unresolved: false,
                other_opens: vec![],
            }],
        )
        .unwrap();

    store.recompute_local_overlaps().unwrap();

    let runner = MockP4Runner::default();
    let tree = build_tree_report(&store, &runner, true).unwrap();
    assert!(tree.cached);
    assert_eq!(tree.workspaces.len(), 3);

    let combat = tree
        .workspaces
        .iter()
        .find(|w| w.workspace_id == "ws-combat")
        .unwrap();
    assert_eq!(combat.opened_total, 3);
    assert_eq!(combat.changelists.len(), 2); // CL #10 + default
    assert_eq!(combat.changelists[0].change, "10");
    assert!(combat.changelists[0].shelved);
    assert_eq!(combat.changelists[0].shelved_count, 2);
    assert_eq!(combat.changelists[1].change, "default");
    assert_eq!(combat.changelists[1].files[0].rel_path, "Game/Config/Unclaimed.ini");
    assert!(combat.changelists[1].files[0].unresolved);

    let weapon_combat = combat.changelists[0]
        .files
        .iter()
        .find(|f| f.depot_path.ends_with("Weapon.cpp"))
        .unwrap();
    assert_eq!(weapon_combat.overlaps, vec!["dev_weapons".to_string()]);
    assert_eq!(weapon_combat.rel_path, "Game/Source/Weapons/Weapon.cpp");

    // Reviewer workspace is excluded from worker overlap alerts
    let review = tree
        .workspaces
        .iter()
        .find(|w| w.workspace_id == "ws-review")
        .unwrap();
    assert!(review.changelists[0].files[0].overlaps.is_empty());
}

#[test]
fn test_file_diff_edit_no_changes_add_delete_binary_and_shelved() {
    use p4_herdr_sidecar::cli::inspect::compute_file_diff;
    use p4_herdr_sidecar::p4::models::OpenedFile;

    let dir = tempdir().unwrap();
    let ws_root = dir.path().join("ws-combat");
    fs::create_dir_all(ws_root.join("Game/Source/Player")).unwrap();
    let added_path = ws_root.join("Game/Source/Player/DashAbility.cpp");
    fs::write(&added_path, "#include \"Player.h\"\nvoid Dash() {}\n").unwrap();
    let nul_path = ws_root.join("Game/Source/Player/RawBlob.dat");
    fs::write(&nul_path, b"PNG\0\x01\x02binary").unwrap();

    let store = Store::open_in_memory().unwrap();
    let ws = make_ws(
        "ws-combat",
        "agent-combat",
        &ws_root.to_string_lossy(),
        "dev_combat",
        "worker",
    );
    store.upsert_workspace(&ws).unwrap();

    store
        .replace_opened_files_for_client(
            "dev_combat",
            &[
                OpenedFile {
                    depot_file: "//depot/Game/Source/Player/PlayerCharacter.h".into(),
                    client_file: Some("//dev_combat/Game/Source/Player/PlayerCharacter.h".into()),
                    local_path: None,
                    rev: Some(1),
                    have_rev: Some(1),
                    head_rev: Some(1),
                    action: "edit".into(),
                    change: "2".into(),
                    file_type: "text".into(),
                    user: "alex".into(),
                    client: "dev_combat".into(),
                    our_lock: false,
                    other_lock: false,
                    exclusive: false,
                    unresolved: false,
                    other_opens: vec![],
                },
                OpenedFile {
                    depot_file: "//depot/Game/Source/Player/PlayerCharacter.cpp".into(),
                    client_file: Some("//dev_combat/Game/Source/Player/PlayerCharacter.cpp".into()),
                    local_path: None,
                    rev: Some(1),
                    have_rev: Some(1),
                    head_rev: Some(1),
                    action: "edit".into(),
                    change: "2".into(),
                    file_type: "text".into(),
                    user: "alex".into(),
                    client: "dev_combat".into(),
                    our_lock: false,
                    other_lock: false,
                    exclusive: false,
                    unresolved: false,
                    other_opens: vec![],
                },
                OpenedFile {
                    depot_file: "//depot/Game/Source/Player/DashAbility.cpp".into(),
                    client_file: Some("//dev_combat/Game/Source/Player/DashAbility.cpp".into()),
                    local_path: Some(added_path.to_string_lossy().into()),
                    rev: None,
                    have_rev: None,
                    head_rev: None,
                    action: "add".into(),
                    change: "2".into(),
                    file_type: "text".into(),
                    user: "alex".into(),
                    client: "dev_combat".into(),
                    our_lock: false,
                    other_lock: false,
                    exclusive: false,
                    unresolved: false,
                    other_opens: vec![],
                },
                OpenedFile {
                    depot_file: "//depot/Game/Source/Player/RawBlob.dat".into(),
                    client_file: Some("//dev_combat/Game/Source/Player/RawBlob.dat".into()),
                    local_path: Some(nul_path.to_string_lossy().into()),
                    rev: None,
                    have_rev: None,
                    head_rev: None,
                    action: "add".into(),
                    change: "2".into(),
                    file_type: "text".into(),
                    user: "alex".into(),
                    client: "dev_combat".into(),
                    our_lock: false,
                    other_lock: false,
                    exclusive: false,
                    unresolved: false,
                    other_opens: vec![],
                },
                OpenedFile {
                    depot_file: "//depot/Game/Source/Player/Legacy.cpp".into(),
                    client_file: Some("//dev_combat/Game/Source/Player/Legacy.cpp".into()),
                    local_path: None,
                    rev: Some(3),
                    have_rev: Some(3),
                    head_rev: Some(3),
                    action: "delete".into(),
                    change: "2".into(),
                    file_type: "text".into(),
                    user: "alex".into(),
                    client: "dev_combat".into(),
                    our_lock: false,
                    other_lock: false,
                    exclusive: false,
                    unresolved: false,
                    other_opens: vec![],
                },
                OpenedFile {
                    depot_file: "//depot/Game/Content/Maps/Arena.umap".into(),
                    client_file: Some("//dev_combat/Game/Content/Maps/Arena.umap".into()),
                    local_path: None,
                    rev: Some(1),
                    have_rev: Some(1),
                    head_rev: Some(2),
                    action: "edit".into(),
                    change: "4".into(),
                    file_type: "binary+l".into(),
                    user: "maya".into(),
                    client: "dev_combat".into(),
                    our_lock: true,
                    other_lock: false,
                    exclusive: true,
                    unresolved: false,
                    other_opens: vec![],
                },
            ],
        )
        .unwrap();

    let runner = MockP4Runner::default()
        .with_response(
            "diff -du -dl //depot/Game/Source/Player/PlayerCharacter.h",
            "--- //depot/Game/Source/Player/PlayerCharacter.h\n+++ /ws/PlayerCharacter.h\n@@ -1,3 +1,5 @@\n class A {\n-    int oldVal;\n+    int newVal;\n+    void Dash();\n };\n",
        )
        .with_response(
            "diff -du -dl //depot/Game/Source/Player/PlayerCharacter.cpp",
            "--- //depot/Game/Source/Player/PlayerCharacter.cpp\n+++ /ws/PlayerCharacter.cpp\n",
        )
        .with_response(
            "print -q //depot/Game/Source/Player/Legacy.cpp#3",
            "int legacy_a = 1;\nint legacy_b = 2;\n",
        )
        .with_response(
            "describe -du -dl -S 42",
            "Change 42 by alex@dev_combat *pending*\n\nDifferences ...\n\n==== //depot/Game/Source/Player/PlayerCharacter.h#1 (text) ====\n\n@@ -1,2 +1,3 @@\n class A {\n+    void ShelvedDash();\n };\n\n==== //depot/Game/Content/Maps/Arena.umap#1 (binary+l) ====\n",
        );

    // 1. Edit with hunks
    let edit_diff = compute_file_diff(
        &store,
        &runner,
        &ws,
        "//depot/Game/Source/Player/PlayerCharacter.h",
        None,
        1500,
    )
    .unwrap();
    assert!(!edit_diff.is_binary);
    assert_eq!(edit_diff.added, 2);
    assert_eq!(edit_diff.deleted, 1);
    assert_eq!(edit_diff.lines[0], "@@ -1,3 +1,5 @@");
    assert!(edit_diff.note.is_none());

    // 2. Edit with no content changes
    let unchanged = compute_file_diff(
        &store,
        &runner,
        &ws,
        "//depot/Game/Source/Player/PlayerCharacter.cpp",
        None,
        1500,
    )
    .unwrap();
    assert!(unchanged.lines.is_empty());
    assert!(unchanged
        .note
        .as_deref()
        .unwrap_or("")
        .contains("No content changes"));

    // 3. Add from disk (UTF-8)
    let add_diff = compute_file_diff(
        &store,
        &runner,
        &ws,
        "//depot/Game/Source/Player/DashAbility.cpp",
        None,
        1500,
    )
    .unwrap();
    assert!(!add_diff.is_binary);
    assert_eq!(add_diff.added, 2);
    assert_eq!(add_diff.deleted, 0);
    assert_eq!(add_diff.lines[0], "@@ -0,0 +1,2 @@");
    assert_eq!(add_diff.lines[1], "+#include \"Player.h\"");

    // 4. Add containing NUL bytes -> detected as binary
    let nul_diff = compute_file_diff(
        &store,
        &runner,
        &ws,
        "//depot/Game/Source/Player/RawBlob.dat",
        None,
        1500,
    )
    .unwrap();
    assert!(nul_diff.is_binary);
    assert!(nul_diff.lines.is_empty());

    // 5. Delete via `p4 print -q <depot>#<have_rev>`
    let del_diff = compute_file_diff(
        &store,
        &runner,
        &ws,
        "//depot/Game/Source/Player/Legacy.cpp",
        None,
        1500,
    )
    .unwrap();
    assert!(!del_diff.is_binary);
    assert_eq!(del_diff.added, 0);
    assert_eq!(del_diff.deleted, 2);
    assert_eq!(del_diff.lines[0], "@@ -1,2 +0,0 @@");
    assert_eq!(del_diff.lines[1], "-int legacy_a = 1;");

    // 6. Binary +l file returns informative note
    let bin_diff = compute_file_diff(
        &store,
        &runner,
        &ws,
        "//depot/Game/Content/Maps/Arena.umap",
        None,
        1500,
    )
    .unwrap();
    assert!(bin_diff.is_binary);
    assert!(bin_diff.lines.is_empty());
    let bin_note = bin_diff.note.unwrap();
    assert!(bin_note.contains("binary+l"));
    assert!(bin_note.contains("have #1"));
    assert!(bin_note.contains("head #2"));

    // 7. Shelved diff extracts only the requested depot section
    let shelved_text = compute_file_diff(
        &store,
        &runner,
        &ws,
        "//depot/Game/Source/Player/PlayerCharacter.h",
        Some(42),
        1500,
    )
    .unwrap();
    assert!(!shelved_text.is_binary);
    assert_eq!(shelved_text.added, 1);
    assert!(shelved_text.lines.iter().any(|l| l.contains("ShelvedDash")));

    let shelved_bin = compute_file_diff(
        &store,
        &runner,
        &ws,
        "//depot/Game/Content/Maps/Arena.umap",
        Some(42),
        1500,
    )
    .unwrap();
    assert!(shelved_bin.is_binary);
    assert!(shelved_bin.lines.is_empty());
}

#[test]
fn test_interactive_dashboard_html_multi_file_diffs_and_xss_escaping() {
    use p4_herdr_sidecar::p4::models::OpenedFile;
    use p4_herdr_sidecar::store::ChangelistRecord;
    use p4_herdr_sidecar::ui::{
        collect_dashboard_snapshot, dashboard_diff_key, render_dashboard_html_interactive,
        DashboardFileDiff,
    };

    let store = Store::open_in_memory().unwrap();
    let ws1 = make_ws("ws-1", "agent-one", "/tmp/ws1", "dev_one", "worker");
    let ws2 = make_ws("ws-2", "agent-two", "/tmp/ws2", "dev_two", "worker");
    store.upsert_workspace(&ws1).unwrap();
    store.upsert_workspace(&ws2).unwrap();

    store
        .upsert_changelist(&ChangelistRecord {
            cl_number: 20,
            workspace_id: "ws-1".into(),
            session_id: None,
            task_key: None,
            kind: String::new(),
            status: "pending".into(),
            description: "CL </script><script>alert(9)</script>".into(),
            shelved: false,
            shelved_count: 0,
            opened_count: 1,
            updated_at: "2026-12-31T00:00:00Z".into(),
        })
        .unwrap();

    store
        .replace_opened_files_for_client(
            "dev_one",
            &[OpenedFile {
                depot_file: "//depot/Game/Foo.cpp".into(),
                client_file: None,
                local_path: None,
                rev: Some(1),
                have_rev: Some(1),
                head_rev: Some(1),
                action: "edit".into(),
                change: "20".into(),
                file_type: "text".into(),
                user: "alex".into(),
                client: "dev_one".into(),
                our_lock: false,
                other_lock: false,
                exclusive: false,
                unresolved: false,
                other_opens: vec![],
            }],
        )
        .unwrap();
    store
        .replace_opened_files_for_client(
            "dev_two",
            &[OpenedFile {
                depot_file: "//depot/Game/Arena.umap".into(),
                client_file: None,
                local_path: None,
                rev: Some(1),
                have_rev: Some(1),
                head_rev: Some(1),
                action: "edit".into(),
                change: "default".into(),
                file_type: "binary+l".into(),
                user: "maya".into(),
                client: "dev_two".into(),
                our_lock: true,
                other_lock: false,
                exclusive: true,
                unresolved: false,
                other_opens: vec![],
            }],
        )
        .unwrap();

    let snap = collect_dashboard_snapshot(&store).unwrap();
    let k1 = dashboard_diff_key("ws-1", "//depot/Game/Foo.cpp");
    let k2 = dashboard_diff_key("ws-2", "//depot/Game/Arena.umap");
    let diffs = vec![
        DashboardFileDiff {
            key: k1.clone(),
            workspace_id: "ws-1".into(),
            workspace_name: "agent-one".into(),
            p4client: "dev_one".into(),
            role: "worker".into(),
            cl: "20".into(),
            cl_description: "CL </script><script>alert(9)</script>".into(),
            cl_kind: "work".into(),
            depot_path: "//depot/Game/Foo.cpp".into(),
            rel_path: "Game/Foo.cpp".into(),
            action: "edit".into(),
            file_type: "text".into(),
            have_rev: Some(1),
            head_rev: Some(1),
            exclusive: false,
            our_lock: false,
            other_lock: false,
            overlaps: vec!["dev_two".into()],
            is_binary: false,
            added: 1,
            deleted: 0,
            truncated: false,
            note: None,
            lines: vec![
                "@@ -1,1 +1,2 @@".into(),
                " int x = 1;".into(),
                "+const char* s = \"</script><img src=x onerror=alert(1)>\";".into(),
            ],
        },
        DashboardFileDiff {
            key: k2.clone(),
            workspace_id: "ws-2".into(),
            workspace_name: "agent-two".into(),
            p4client: "dev_two".into(),
            role: "worker".into(),
            cl: "default".into(),
            cl_description: String::new(),
            cl_kind: "work".into(),
            depot_path: "//depot/Game/Arena.umap".into(),
            rel_path: "Game/Arena.umap".into(),
            action: "edit".into(),
            file_type: "binary+l".into(),
            have_rev: Some(1),
            head_rev: Some(1),
            exclusive: true,
            our_lock: true,
            other_lock: false,
            overlaps: vec![],
            is_binary: true,
            added: 0,
            deleted: 0,
            truncated: false,
            note: Some("Binary file (binary+l) · edit · locked by you · have #1 · head #1".into()),
            lines: vec![],
        },
    ];

    let html = render_dashboard_html_interactive(&snap, &diffs, Some(&k1), None, None);

    // Clickable rows for BOTH workspaces (including default CL)
    assert!(html.contains(&format!("data-diff-key='{k1}'")));
    assert!(html.contains(&format!("data-diff-key='{k2}'")));
    assert!(html.contains("id='px-diffs-data'"));
    assert!(html.contains("Unified Diff Viewer"));

    // XSS safety: no unescaped </script> or <img> anywhere in HTML or embedded JSON!
    assert!(!html.contains("</script><script>alert(9)</script>"));
    assert!(!html.contains("<img src=x onerror=alert(1)>"));
    assert!(html.contains("\\u003c/script\\u003e"));
    // Self-contained: zero external CDN links
    assert!(!html.contains("https://"));
    assert!(!html.contains("http://"));
}

#[test]
fn test_review_command_template_expansion_handles_spaces_and_quotes() {
    use p4_herdr_sidecar::ui::{
        expand_review_template, expand_review_url, split_command_template, ReviewTemplateContext,
    };

    let ctx = ReviewTemplateContext {
        cl: "48219".into(),
        client: "dev_game_combat".into(),
        port: "ssl:p4.studio.local:1666".into(),
        user: "alex".into(),
        root: "/Users/alex/My Workspaces/Game Main".into(),
        workspace: "ws-combat".into(),
        shelved: true,
        diff_file: Some("/tmp/px-review-ws-combat-48219.diff".into()),
    };

    let argv = expand_review_template(
        "review-cli from-p4 {cl} --cwd {root} --port {port} --client {client} --user {user} --title \"CL {cl} ({workspace})\" --diff {diff_file}",
        &ctx,
    )
    .unwrap();

    assert_eq!(
        argv,
        vec![
            "review-cli",
            "from-p4",
            "48219",
            "--cwd",
            "/Users/alex/My Workspaces/Game Main",
            "--port",
            "ssl:p4.studio.local:1666",
            "--client",
            "dev_game_combat",
            "--user",
            "alex",
            "--title",
            "CL 48219 (ws-combat)",
            "--diff",
            "/tmp/px-review-ws-combat-48219.diff",
        ]
    );

    // Unterminated quote must error cleanly
    assert!(split_command_template("review-cli \"unclosed").is_err());

    // Review URL only allows http/https schemes
    assert_eq!(
        expand_review_url("http://127.0.0.1:4318/?bundle=cl-{cl}.clarity.json", &ctx).as_deref(),
        Some("http://127.0.0.1:4318/?bundle=cl-48219.clarity.json")
    );
    assert_eq!(expand_review_url("javascript:alert(1)", &ctx), None);
}

#[test]
fn test_dashboard_html_renders_optional_review_url_links() {
    use p4_herdr_sidecar::store::ChangelistRecord;
    use p4_herdr_sidecar::ui::{
        collect_dashboard_snapshot, render_dashboard_html_interactive_with_review_url,
    };

    let store = Store::open_in_memory().unwrap();
    let ws = make_ws("ws-1", "agent-one", "/tmp/ws1", "dev_one", "worker");
    store.upsert_workspace(&ws).unwrap();
    store
        .upsert_changelist(&ChangelistRecord {
            cl_number: 5512,
            workspace_id: "ws-1".into(),
            session_id: None,
            task_key: Some("dash".into()),
            kind: String::new(),
            status: "pending".into(),
            description: "Dash refactor".into(),
            shelved: true,
            shelved_count: 2,
            opened_count: 2,
            updated_at: "2026-12-31T00:00:00Z".into(),
        })
        .unwrap();

    let snap = collect_dashboard_snapshot(&store).unwrap();
    let html = render_dashboard_html_interactive_with_review_url(
        &snap,
        &[],
        None,
        None,
        None,
        Some("http://127.0.0.1:4318/?bundle=cl-{cl}.clarity.json"),
    );

    assert!(html.contains("href='http://127.0.0.1:4318/?bundle=cl-5512.clarity.json'"));
    assert!(html.contains("Review ↗"));
}

#[test]
fn test_dashboard_workbench_aria_tree_controls_filters_and_guardrails_drawer() {
    use p4_herdr_sidecar::p4::models::OpenedFile;
    use p4_herdr_sidecar::store::{ChangelistRecord, SessionRecord};
    use p4_herdr_sidecar::ui::{
        collect_dashboard_snapshot, dashboard_diff_key, render_dashboard_html_interactive,
        DashboardFileDiff,
    };

    let store = Store::open_in_memory().unwrap();
    let ws_worker = make_ws("ws-combat", "agent-combat", "/tmp/combat", "dev_combat", "worker");
    let ws_review = make_ws("ws-review", "review-lead", "/tmp/review", "dev_review", "reviewer");
    store.upsert_workspace(&ws_worker).unwrap();
    store.upsert_workspace(&ws_review).unwrap();

    store
        .upsert_session(&SessionRecord {
            session_id: "sess-combat".into(),
            herdr_ref: Some("pane-1".into()),
            workspace_id: "ws-combat".into(),
            agent_name: "claude-code".into(),
            task_key: Some("feat-dash".into()),
            state: "active".into(),
            active_cl: Some(301),
            started_at: "2026-12-31T00:00:00Z".into(),
            last_seen_at: "2026-12-31T00:00:00Z".into(),
        })
        .unwrap();

    store
        .upsert_changelist(&ChangelistRecord {
            cl_number: 301,
            workspace_id: "ws-combat".into(),
            session_id: Some("sess-combat".into()),
            task_key: Some("feat-dash".into()),
            kind: String::new(),
            status: "pending".into(),
            description: "Dash burst tuning".into(),
            shelved: true,
            shelved_count: 1,
            opened_count: 2,
            updated_at: "2026-12-31T00:00:00Z".into(),
        })
        .unwrap();

    store
        .replace_opened_files_for_client(
            "dev_combat",
            &[
                OpenedFile {
                    depot_file: "//depot/Game/Source/Player/Dash.cpp".into(),
                    client_file: None,
                    local_path: None,
                    rev: Some(3),
                    have_rev: Some(3),
                    head_rev: Some(4),
                    action: "edit".into(),
                    change: "301".into(),
                    file_type: "text".into(),
                    user: "alex".into(),
                    client: "dev_combat".into(),
                    our_lock: false,
                    other_lock: false,
                    exclusive: false,
                    unresolved: false,
                    other_opens: vec![],
                },
                OpenedFile {
                    depot_file: "//depot/Game/Source/Player/Dash.h".into(),
                    client_file: None,
                    local_path: None,
                    rev: Some(1),
                    have_rev: Some(1),
                    head_rev: Some(1),
                    action: "edit".into(),
                    change: "301".into(),
                    file_type: "text".into(),
                    user: "alex".into(),
                    client: "dev_combat".into(),
                    our_lock: false,
                    other_lock: false,
                    exclusive: false,
                    unresolved: false,
                    other_opens: vec![],
                },
            ],
        )
        .unwrap();

    store
        .record_overlap_event(
            "//depot/Game/Source/Player/Dash.cpp",
            "dev_combat",
            "dev_weapons",
            "local_edit_overlap",
            "Both workspaces editing Dash.cpp",
        )
        .unwrap();

    store
        .create_approval_request(
            "fp-submit-301",
            "p4 submit -c 301",
            Some("ws-combat"),
            Some("sess-combat"),
            Some("claude-code"),
            "Submit requires human confirmation",
        )
        .unwrap();

    let snap = collect_dashboard_snapshot(&store).unwrap();
    let k1 = dashboard_diff_key("ws-combat", "//depot/Game/Source/Player/Dash.cpp");
    let k2 = dashboard_diff_key("ws-combat", "//depot/Game/Source/Player/Dash.h");

    let diffs = vec![
        DashboardFileDiff {
            key: k1.clone(),
            workspace_id: "ws-combat".into(),
            workspace_name: "agent-combat".into(),
            p4client: "dev_combat".into(),
            role: "worker".into(),
            cl: "301".into(),
            cl_description: "Dash burst tuning".into(),
            cl_kind: "work".into(),
            depot_path: "//depot/Game/Source/Player/Dash.cpp".into(),
            rel_path: "Game/Source/Player/Dash.cpp".into(),
            action: "edit".into(),
            file_type: "text".into(),
            have_rev: Some(3),
            head_rev: Some(4),
            exclusive: false,
            our_lock: false,
            other_lock: false,
            overlaps: vec!["dev_weapons".into()],
            is_binary: false,
            added: 2,
            deleted: 1,
            truncated: false,
            note: None,
            lines: vec![
                "@@ -10,3 +10,4 @@ void UDash::Start()".into(),
                " float Speed = 600.f;".into(),
                "-float Cost = 25.f;".into(),
                "+float Cost = 18.f;".into(),
                "+bool bBurst = true;".into(),
                "@@ -42,2 +43,2 @@ void UDash::Stop()".into(),
                " bActive = false;".into(),
            ],
        },
        DashboardFileDiff {
            key: k2.clone(),
            workspace_id: "ws-combat".into(),
            workspace_name: "agent-combat".into(),
            p4client: "dev_combat".into(),
            role: "worker".into(),
            cl: "301".into(),
            cl_description: "Dash burst tuning".into(),
            cl_kind: "work".into(),
            depot_path: "//depot/Game/Source/Player/Dash.h".into(),
            rel_path: "Game/Source/Player/Dash.h".into(),
            action: "edit".into(),
            file_type: "text".into(),
            have_rev: Some(1),
            head_rev: Some(1),
            exclusive: false,
            our_lock: false,
            other_lock: false,
            overlaps: vec![],
            is_binary: false,
            added: 1,
            deleted: 0,
            truncated: false,
            note: None,
            lines: vec!["@@ -1,1 +1,2 @@".into(), "+bool bBurst;".into()],
        },
    ];

    let html = render_dashboard_html_interactive(&snap, &diffs, Some(&k1), None, None);

    // WAI-ARIA tree roles and attributes
    assert!(html.contains("role=\"tree\""));
    assert!(html.contains("role='treeitem'"));
    assert!(html.contains("role='group'"));
    assert!(html.contains("aria-expanded='true'"));
    assert!(html.contains("aria-selected='true'"));
    assert!(html.contains("aria-selected='false'"));

    // Search input & composable multi-facet filter toolbar + workspace strip + chips + live status
    assert!(html.contains("id=\"px-search\""));
    assert!(html.contains("type=\"search\""));
    assert!(html.contains("id=\"px-filter-toolbar\" role=\"toolbar\""));
    assert!(html.contains("data-facet=\"reset\" data-value=\"all\" aria-pressed=\"true\""));
    assert!(html.contains("data-facet=\"kind\" data-value=\"work\""));
    assert!(html.contains("data-facet=\"kind\" data-value=\"review\""));
    assert!(html.contains("data-facet=\"kind\" data-value=\"shelved\""));
    assert!(html.contains("data-facet=\"kind\" data-value=\"default\""));
    assert!(html.contains("data-facet=\"status\" data-value=\"alerts\""));
    assert!(html.contains("data-facet=\"status\" data-value=\"overlaps\""));
    assert!(html.contains("data-facet=\"action\" data-value=\"edit\""));
    assert!(html.contains("id=\"px-active-chips\""));
    assert!(html.contains("id=\"px-filter-status\" class=\"sr-only\" role=\"status\" aria-live=\"polite\""));
    assert!(html.contains("id='px-ws-strip' role='toolbar'"));
    assert!(html.contains("data-facet='ws' data-value='ws-combat'"));
    assert!(html.contains("data-facet='ws' data-value='ws-review'"));
    assert!(html.contains("class='gr-item gr-clickable' data-gr-depot='//depot/Game/Source/Player/Dash.cpp' data-gr-primary='dev_combat' data-gr-conflict='dev_weapons'"));

    // Unified/Split diff toggle + Word/Syntax/Wrap display controls
    assert!(html.contains("id=\"px-mode-unified\" data-diff-mode=\"unified\""));
    assert!(html.contains("id=\"px-mode-split\" data-diff-mode=\"split\""));
    assert!(html.contains("id=\"px-opt-word\""));
    assert!(html.contains("id=\"px-opt-syntax\""));
    assert!(html.contains("id=\"px-opt-wrap\""));

    // CVD-safe & Light/Dark theme toggles
    assert!(html.contains("id=\"px-btn-cvd\""));
    assert!(html.contains("id=\"px-btn-theme\""));
    assert!(html.contains("html[data-cvd=\"true\"]"));
    assert!(html.contains("html[data-theme=\"light\"]"));

    // Hunk navigation controls & multi-hunk count
    assert!(html.contains("id=\"px-hunk-prev\""));
    assert!(html.contains("id=\"px-hunk-next\""));
    assert!(html.contains("id=\"px-hunk-pos\">Hunk 1 / 2</span>"));
    assert!(html.contains("void UDash::Start()"));
    assert!(html.contains("void UDash::Stop()"));

    // Copy-path action
    assert!(html.contains("id=\"px-copy-path\""));
    assert!(html.contains("aria-label=\"Copy depot path\""));

    // Guardrails/Gates drawer with overlaps and pending approval rows
    assert!(html.contains("id=\"px-guardrails\""));
    assert!(html.contains("id=\"px-gr-toggle\""));
    assert!(html.contains("id=\"px-tab-overlaps\""));
    assert!(html.contains("id=\"px-tab-gates\""));
    assert!(html.contains("id=\"px-panel-overlaps\""));
    assert!(html.contains("id=\"px-panel-gates\""));
    assert!(html.contains("Both workspaces editing Dash.cpp"));
    assert!(html.contains("p4 submit -c 301"));
    assert!(html.contains("Submit requires human confirmation"));
}

#[test]
fn test_dashboard_workbench_binary_lock_card_and_outdated_revision_metadata() {
    use p4_herdr_sidecar::p4::models::OpenedFile;
    use p4_herdr_sidecar::ui::{
        collect_dashboard_snapshot, dashboard_diff_key, render_dashboard_html_interactive,
        DashboardFileDiff,
    };

    let store = Store::open_in_memory().unwrap();
    let ws = make_ws("ws-art", "agent-art", "/tmp/art", "dev_art", "worker");
    store.upsert_workspace(&ws).unwrap();
    store
        .replace_opened_files_for_client(
            "dev_art",
            &[
                OpenedFile {
                    depot_file: "//depot/Game/Content/Maps/Arena.umap".into(),
                    client_file: None,
                    local_path: None,
                    rev: Some(2),
                    have_rev: Some(2),
                    head_rev: Some(5),
                    action: "edit".into(),
                    change: "default".into(),
                    file_type: "binary+l".into(),
                    user: "alex".into(),
                    client: "dev_art".into(),
                    our_lock: true,
                    other_lock: false,
                    exclusive: true,
                    unresolved: false,
                    other_opens: vec![],
                },
                OpenedFile {
                    depot_file: "//depot/Game/Content/Audio/Theme.uasset".into(),
                    client_file: None,
                    local_path: None,
                    rev: Some(4),
                    have_rev: Some(4),
                    head_rev: Some(4),
                    action: "edit".into(),
                    change: "default".into(),
                    file_type: "binary+l".into(),
                    user: "alex".into(),
                    client: "dev_art".into(),
                    our_lock: false,
                    other_lock: true,
                    exclusive: true,
                    unresolved: false,
                    other_opens: vec![],
                },
            ],
        )
        .unwrap();

    let snap = collect_dashboard_snapshot(&store).unwrap();
    let k_ours = dashboard_diff_key("ws-art", "//depot/Game/Content/Maps/Arena.umap");
    let k_other = dashboard_diff_key("ws-art", "//depot/Game/Content/Audio/Theme.uasset");

    let diff_ours = DashboardFileDiff {
        key: k_ours.clone(),
        workspace_id: "ws-art".into(),
        workspace_name: "agent-art".into(),
        p4client: "dev_art".into(),
        role: "worker".into(),
        cl: "default".into(),
        cl_description: String::new(),
        cl_kind: "work".into(),
        depot_path: "//depot/Game/Content/Maps/Arena.umap".into(),
        rel_path: "Game/Content/Maps/Arena.umap".into(),
        action: "edit".into(),
        file_type: "binary+l".into(),
        have_rev: Some(2),
        head_rev: Some(5),
        exclusive: true,
        our_lock: true,
        other_lock: false,
        overlaps: vec![],
        is_binary: true,
        added: 0,
        deleted: 0,
        truncated: false,
        note: Some("Binary file (binary+l) locked exclusively by you".into()),
        lines: vec![],
    };

    let diff_other = DashboardFileDiff {
        key: k_other.clone(),
        workspace_id: "ws-art".into(),
        workspace_name: "agent-art".into(),
        p4client: "dev_art".into(),
        role: "worker".into(),
        cl: "default".into(),
        cl_description: String::new(),
        cl_kind: "work".into(),
        depot_path: "//depot/Game/Content/Audio/Theme.uasset".into(),
        rel_path: "Game/Content/Audio/Theme.uasset".into(),
        action: "edit".into(),
        file_type: "binary+l".into(),
        have_rev: Some(4),
        head_rev: Some(4),
        exclusive: true,
        our_lock: false,
        other_lock: true,
        overlaps: vec![],
        is_binary: true,
        added: 0,
        deleted: 0,
        truncated: false,
        note: Some("Locked by another client".into()),
        lines: vec![],
    };

    let html_ours = render_dashboard_html_interactive(
        &snap,
        &[diff_ours.clone(), diff_other.clone()],
        Some(&k_ours),
        None,
        None,
    );
    assert!(html_ours.contains("Binary Asset — No Textual Diff"));
    assert!(html_ours.contains("diff-meta-card"));
    assert!(html_ours.contains("diff-meta-grid"));
    assert!(html_ours.contains("Exclusive lock (+l) held by you"));
    assert!(html_ours.contains("have #2 · head #5"));
    assert!(html_ours.contains("class=\"diff-revs rev-outdated\""));
    assert!(html_ours.contains("title='Outdated: have #2 < head #5'"));

    let html_other = render_dashboard_html_interactive(
        &snap,
        &[diff_ours, diff_other],
        Some(&k_other),
        None,
        None,
    );
    assert!(html_other.contains("Locked by another client"));
    assert!(html_other.contains("LOCKED(other)"));
}

#[test]
fn test_dashboard_workbench_strict_xss_safety_and_zero_external_urls() {
    use p4_herdr_sidecar::p4::models::OpenedFile;
    use p4_herdr_sidecar::store::ChangelistRecord;
    use p4_herdr_sidecar::ui::{
        collect_dashboard_snapshot, dashboard_diff_key, render_dashboard_html_interactive,
        DashboardFileDiff,
    };

    let xss_script = "</script><script>alert('ws')</script>";
    let xss_img = "<img src=x onerror=alert('cl')>";
    let xss_svg = "\"><svg onload=alert('path')>";
    let xss_diff = "<script>alert('diff')</script><img src=x onerror=alert(9)>";
    let xss_ovl = "<script>alert('ovl')</script>";

    let store = Store::open_in_memory().unwrap();
    let ws = make_ws(
        "ws-xss",
        xss_script,
        "/tmp/ws-xss",
        "dev_xss_client",
        "worker",
    );
    store.upsert_workspace(&ws).unwrap();

    store
        .upsert_changelist(&ChangelistRecord {
            cl_number: 777,
            workspace_id: "ws-xss".into(),
            session_id: None,
            task_key: Some(xss_img.into()),
            kind: String::new(),
            status: "pending".into(),
            description: format!("Fix {xss_img} {xss_script}"),
            shelved: false,
            shelved_count: 0,
            opened_count: 1,
            updated_at: "2026-12-31T00:00:00Z".into(),
        })
        .unwrap();

    let evil_depot = format!("//depot/Game/Source/{xss_svg}.cpp");
    store
        .replace_opened_files_for_client(
            "dev_xss_client",
            &[OpenedFile {
                depot_file: evil_depot.clone(),
                client_file: None,
                local_path: None,
                rev: Some(1),
                have_rev: Some(1),
                head_rev: Some(1),
                action: "edit".into(),
                change: "777".into(),
                file_type: "text".into(),
                user: "alex".into(),
                client: "dev_xss_client".into(),
                our_lock: false,
                other_lock: false,
                exclusive: false,
                unresolved: false,
                other_opens: vec![],
            }],
        )
        .unwrap();

    store
        .record_overlap_event(
            &evil_depot,
            "dev_xss_client",
            "dev_other",
            "local_edit_overlap",
            xss_ovl,
        )
        .unwrap();

    let snap = collect_dashboard_snapshot(&store).unwrap();
    let key = dashboard_diff_key("ws-xss", &evil_depot);
    let diffs = vec![DashboardFileDiff {
        key: key.clone(),
        workspace_id: "ws-xss".into(),
        workspace_name: xss_script.into(),
        p4client: "dev_xss_client".into(),
        role: "worker".into(),
        cl: "777".into(),
        cl_description: format!("Fix {xss_img} {xss_script}"),
        cl_kind: "work".into(),
        depot_path: evil_depot.clone(),
        rel_path: format!("Game/Source/{xss_svg}.cpp"),
        action: "edit".into(),
        file_type: "text".into(),
        have_rev: Some(1),
        head_rev: Some(1),
        exclusive: false,
        our_lock: false,
        other_lock: false,
        overlaps: vec![xss_ovl.into()],
        is_binary: false,
        added: 1,
        deleted: 0,
        truncated: false,
        note: Some(xss_diff.into()),
        lines: vec![
            format!("@@ -1,1 +1,2 @@ {xss_svg}"),
            format!("+const char* p = \"{xss_diff}\";"),
        ],
    }];

    let html = render_dashboard_html_interactive(&snap, &diffs, Some(&key), None, None);

    // Zero raw injected HTML/script payloads anywhere in SSR markup or embedded JSON
    assert!(!html.contains("<script>alert("));
    assert!(!html.contains("</script><script>"));
    assert!(!html.contains("<img src=x onerror="));
    assert!(!html.contains("<svg onload="));

    // Escaped versions are present in SSR HTML and JSON script blocks
    assert!(html.contains("&lt;script&gt;alert(&#39;ovl&#39;)&lt;/script&gt;"));
    assert!(html.contains("\\u003c/script\\u003e"));

    // Zero unsafe DOM HTML injection APIs in generated JS
    assert!(!html.contains("innerHTML"));
    assert!(!html.contains("outerHTML"));
    assert!(!html.contains("insertAdjacentHTML"));
    assert!(!html.contains("document.write"));

    // Strictly self-contained: zero external URLs when review_url_template is None
    assert!(!html.contains("http://"));
    assert!(!html.contains("https://"));
}

#[test]
fn test_peer_workspaces_cl_kind_and_review_cl_overlap_exclusion() {
    use p4_herdr_sidecar::p4::models::OpenedFile;
    use p4_herdr_sidecar::store::ChangelistRecord;

    let store = Store::open_in_memory().unwrap();
    let ws1 = make_ws("ws-1", "peer-alpha", "/tmp/peer-alpha", "dev_peer_1", "worker");
    let ws2 = make_ws("ws-2", "peer-beta", "/tmp/peer-beta", "dev_peer_2", "worker");
    let ws3 = make_ws("ws-3", "peer-gamma", "/tmp/peer-gamma", "dev_peer_3", "worker");
    store.upsert_workspace(&ws1).unwrap();
    store.upsert_workspace(&ws2).unwrap();
    store.upsert_workspace(&ws3).unwrap();

    // ws-1: explicit work CL editing Weapon.cpp and Ammo.cpp
    store
        .upsert_changelist(&ChangelistRecord {
            cl_number: 401,
            workspace_id: "ws-1".into(),
            session_id: None,
            task_key: Some("feat-weapon".into()),
            kind: "work".into(),
            status: "pending".into(),
            description: "Weapon recoil pass".into(),
            shelved: false,
            shelved_count: 0,
            opened_count: 2,
            updated_at: "2026-12-31T00:00:00Z".into(),
        })
        .unwrap();

    // ws-2: default work CL editing Weapon.cpp
    store
        .upsert_changelist(&ChangelistRecord {
            cl_number: 402,
            workspace_id: "ws-2".into(),
            session_id: None,
            task_key: Some("feat-damage".into()),
            kind: String::new(),
            status: "pending".into(),
            description: "Weapon damage curve".into(),
            shelved: false,
            shelved_count: 0,
            opened_count: 1,
            updated_at: "2026-12-31T00:00:00Z".into(),
        })
        .unwrap();

    // ws-3: two review CLs — explicit kind="review" on Weapon.cpp, and #review convention on Ammo.cpp
    store
        .upsert_changelist(&ChangelistRecord {
            cl_number: 403,
            workspace_id: "ws-3".into(),
            session_id: None,
            task_key: Some("audit-weapon".into()),
            kind: "review".into(),
            status: "pending".into(),
            description: "Inspect weapon recoil".into(),
            shelved: false,
            shelved_count: 0,
            opened_count: 1,
            updated_at: "2026-12-31T00:00:00Z".into(),
        })
        .unwrap();
    store
        .upsert_changelist(&ChangelistRecord {
            cl_number: 404,
            workspace_id: "ws-3".into(),
            session_id: None,
            task_key: Some("audit-ammo".into()),
            kind: String::new(),
            status: "pending".into(),
            description: "Inspect ammo balance #review".into(),
            shelved: false,
            shelved_count: 0,
            opened_count: 1,
            updated_at: "2026-12-31T00:00:00Z".into(),
        })
        .unwrap();

    let mk_opened = |depot: &str, client: &str, cl: &str| OpenedFile {
        depot_file: depot.into(),
        client_file: None,
        local_path: None,
        rev: Some(1),
        have_rev: Some(1),
        head_rev: Some(1),
        action: "edit".into(),
        change: cl.into(),
        file_type: "text".into(),
        user: "alex".into(),
        client: client.into(),
        our_lock: false,
        other_lock: false,
        exclusive: false,
        unresolved: false,
        other_opens: vec![],
    };

    store
        .replace_opened_files_for_client(
            "dev_peer_1",
            &[
                mk_opened("//depot/Game/Source/Weapons/Weapon.cpp", "dev_peer_1", "401"),
                mk_opened("//depot/Game/Source/Weapons/Ammo.cpp", "dev_peer_1", "401"),
            ],
        )
        .unwrap();
    store
        .replace_opened_files_for_client(
            "dev_peer_2",
            &[mk_opened(
                "//depot/Game/Source/Weapons/Weapon.cpp",
                "dev_peer_2",
                "402",
            )],
        )
        .unwrap();
    store
        .replace_opened_files_for_client(
            "dev_peer_3",
            &[
                mk_opened("//depot/Game/Source/Weapons/Weapon.cpp", "dev_peer_3", "403"),
                mk_opened("//depot/Game/Source/Weapons/Ammo.cpp", "dev_peer_3", "404"),
            ],
        )
        .unwrap();

    let detected = store.recompute_local_overlaps().unwrap();
    assert_eq!(detected.len(), 1, "only ws-1 <-> ws-2 work CLs should overlap");
    let ov = &detected[0];
    assert_eq!(ov.depot_path, "//depot/Game/Source/Weapons/Weapon.cpp");
    let pair = [ov.primary_client.as_str(), ov.conflicting_client.as_str()];
    assert!(pair.contains(&"dev_peer_1"));
    assert!(pair.contains(&"dev_peer_2"));
    assert!(!pair.contains(&"dev_peer_3"));

    let active = store.list_active_overlaps().unwrap();
    assert_eq!(active.len(), 1);
    assert!(active
        .iter()
        .all(|o| o.primary_client != "dev_peer_3" && o.conflicting_client != "dev_peer_3"));
}

#[test]
fn test_dashboard_html_three_peer_workspaces_omits_worker_chips_and_renders_review_cl_and_ws_strip() {
    use p4_herdr_sidecar::p4::models::OpenedFile;
    use p4_herdr_sidecar::store::ChangelistRecord;
    use p4_herdr_sidecar::ui::{
        collect_dashboard_snapshot, dashboard_diff_key, render_dashboard_html_interactive,
        DashboardFileDiff,
    };

    let store = Store::open_in_memory().unwrap();
    store
        .upsert_workspace(&make_ws("ws-1", "peer-alpha", "/tmp/p1", "dev_peer_1", "worker"))
        .unwrap();
    store
        .upsert_workspace(&make_ws("ws-2", "peer-beta", "/tmp/p2", "dev_peer_2", "worker"))
        .unwrap();
    store
        .upsert_workspace(&make_ws("ws-3", "peer-gamma", "/tmp/p3", "dev_peer_3", "worker"))
        .unwrap();

    store
        .upsert_changelist(&ChangelistRecord {
            cl_number: 501,
            workspace_id: "ws-1".into(),
            session_id: None,
            task_key: Some("feat-w1".into()),
            kind: "work".into(),
            status: "pending".into(),
            description: "Weapon recoil".into(),
            shelved: false,
            shelved_count: 0,
            opened_count: 1,
            updated_at: "2026-12-31T00:00:00Z".into(),
        })
        .unwrap();
    store
        .upsert_changelist(&ChangelistRecord {
            cl_number: 502,
            workspace_id: "ws-2".into(),
            session_id: None,
            task_key: Some("feat-w2".into()),
            kind: "work".into(),
            status: "pending".into(),
            description: "Weapon spread".into(),
            shelved: false,
            shelved_count: 0,
            opened_count: 1,
            updated_at: "2026-12-31T00:00:00Z".into(),
        })
        .unwrap();
    store
        .upsert_changelist(&ChangelistRecord {
            cl_number: 503,
            workspace_id: "ws-3".into(),
            session_id: None,
            task_key: Some("rev-w3".into()),
            kind: "review".into(),
            status: "pending".into(),
            description: "Review weapon changes".into(),
            shelved: true,
            shelved_count: 1,
            opened_count: 1,
            updated_at: "2026-12-31T00:00:00Z".into(),
        })
        .unwrap();

    let mk_opened = |client: &str, cl: &str| OpenedFile {
        depot_file: "//depot/Game/Source/Weapons/Weapon.cpp".into(),
        client_file: None,
        local_path: None,
        rev: Some(2),
        have_rev: Some(2),
        head_rev: Some(2),
        action: "edit".into(),
        change: cl.into(),
        file_type: "text".into(),
        user: "alex".into(),
        client: client.into(),
        our_lock: false,
        other_lock: false,
        exclusive: false,
        unresolved: false,
        other_opens: vec![],
    };

    store
        .replace_opened_files_for_client("dev_peer_1", &[mk_opened("dev_peer_1", "501")])
        .unwrap();
    store
        .replace_opened_files_for_client("dev_peer_2", &[mk_opened("dev_peer_2", "502")])
        .unwrap();
    store
        .replace_opened_files_for_client("dev_peer_3", &[mk_opened("dev_peer_3", "503")])
        .unwrap();
    store.recompute_local_overlaps().unwrap();

    let snap = collect_dashboard_snapshot(&store).unwrap();
    let k1 = dashboard_diff_key("ws-1", "//depot/Game/Source/Weapons/Weapon.cpp");
    let diffs = vec![DashboardFileDiff {
        key: k1.clone(),
        workspace_id: "ws-1".into(),
        workspace_name: "peer-alpha".into(),
        p4client: "dev_peer_1".into(),
        role: "worker".into(),
        cl: "501".into(),
        cl_description: "Weapon recoil".into(),
        cl_kind: "work".into(),
        depot_path: "//depot/Game/Source/Weapons/Weapon.cpp".into(),
        rel_path: "Game/Source/Weapons/Weapon.cpp".into(),
        action: "edit".into(),
        file_type: "text".into(),
        have_rev: Some(2),
        head_rev: Some(2),
        exclusive: false,
        our_lock: false,
        other_lock: false,
        overlaps: vec!["dev_peer_2".into()],
        is_binary: false,
        added: 1,
        deleted: 0,
        truncated: false,
        note: None,
        lines: vec!["@@ -1,1 +1,2 @@".into(), "+float Recoil = 1.2f;".into()],
    }];

    let html = render_dashboard_html_interactive(&snap, &diffs, Some(&k1), None, None);

    // Redundant `worker` role chips are omitted when all workspaces are worker peers
    assert!(
        !html.contains(">worker</span>"),
        "homogeneous worker peer workspaces must not render redundant worker role chips"
    );

    // Review badge appears on the review CL row
    assert!(html.contains(
        "<span class='chip chip-purple' title='Review CL — excluded from work-vs-work overlap alerts'>Review</span>"
    ));

    // #px-ws-strip renders pills for all 3 peer workspaces
    assert!(html.contains("id='px-ws-strip'"));
    assert!(html.contains("data-facet='ws' data-value='ws-1'"));
    assert!(html.contains("data-facet='ws' data-value='ws-2'"));
    assert!(html.contains("data-facet='ws' data-value='ws-3'"));

    // Guardrails overlap item is an interactive <button> with data-gr-* attributes
    assert!(html.contains("<button type='button' class='gr-item gr-clickable'"));
    assert!(html.contains("data-gr-depot='//depot/Game/Source/Weapons/Weapon.cpp'"));
    assert!(html.contains("data-gr-primary='dev_peer_1'"));
    assert!(html.contains("data-gr-conflict='dev_peer_2'"));
}

#[test]
fn test_cli_claim_cl_kind_and_init_role_validation() {
    use p4_herdr_sidecar::cli::changelist::{claim_cl_core_with_kind, normalize_cl_kind};
    use p4_herdr_sidecar::cli::init_env::normalize_workspace_role;

    // normalize_cl_kind accepts work, review, empty/None; rejects unknown values
    assert_eq!(normalize_cl_kind(None).unwrap(), "");
    assert_eq!(normalize_cl_kind(Some("  ")).unwrap(), "");
    assert_eq!(normalize_cl_kind(Some("work")).unwrap(), "work");
    assert_eq!(normalize_cl_kind(Some("REVIEW")).unwrap(), "review");
    let bad_kind = normalize_cl_kind(Some("hotfix")).unwrap_err();
    assert!(
        bad_kind.to_string().contains("expected `work` or `review`"),
        "unexpected error: {bad_kind}"
    );

    // claim_cl_core_with_kind persists explicit `review` kind and rejects invalid kind
    let store = Store::open_in_memory().unwrap();
    let ws = make_ws("ws-peer", "peer-1", "/tmp/peer-1", "dev_peer_1", "worker");
    store.upsert_workspace(&ws).unwrap();

    let runner = MockP4Runner::default()
        .with_response("change -i", "Change 601 created.\n")
        .with_response("changes -s pending", "");

    let err = claim_cl_core_with_kind(
        &store,
        &runner,
        &ws,
        "bad-task",
        Some("Invalid kind test"),
        Some("sess-1"),
        Some("codex"),
        false,
        Some("staging"),
    )
    .unwrap_err();
    assert!(err.to_string().contains("invalid --kind"));

    let claimed = claim_cl_core_with_kind(
        &store,
        &runner,
        &ws,
        "rev-weapon",
        Some("Inspect weapon refactor"),
        Some("sess-1"),
        Some("codex"),
        false,
        Some("review"),
    )
    .unwrap();
    assert_eq!(claimed.cl_number, 601);
    assert_eq!(claimed.kind, "review");

    let cls = store.list_changelists(Some("ws-peer")).unwrap();
    assert_eq!(cls.len(), 1);
    assert_eq!(cls[0].cl_number, 601);
    assert_eq!(cls[0].kind, "review");

    // normalize_workspace_role accepts worker | reviewer | integration; rejects unknown values
    assert_eq!(normalize_workspace_role("worker").unwrap(), "worker");
    assert_eq!(normalize_workspace_role(" Reviewer ").unwrap(), "reviewer");
    assert_eq!(normalize_workspace_role("INTEGRATION").unwrap(), "integration");
    let bad_role = normalize_workspace_role("admin").unwrap_err();
    assert!(
        bad_role
            .to_string()
            .contains("expected `worker`, `reviewer`, or `integration`"),
        "unexpected error: {bad_role}"
    );
    assert!(normalize_workspace_role("").is_err());
}
