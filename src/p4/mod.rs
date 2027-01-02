pub mod mcp;
pub mod models;
pub mod ztag;

use anyhow::{anyhow, Context, Result};
use models::{
    CommandTier, OpenedFile, P4Info, PendingChangelist, ReconcileItem, ShelvedFile, ZTagRecord,
};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Explicit field list for `p4 fstat -T` matching every field read by `ztag::records_to_opened_files`.
/// Helix Core expands base array tags (`otherOpen`, `otherAction`, `otherChange`, `otherLock`)
/// to include all indexed entries (`otherOpen0..N`, `otherAction0..N`, `otherChange0..N`, `otherLock0..N`).
pub const FSTAT_OPENED_FIELDS: &str = "depotFile,clientFile,path,action,change,type,headType,rev,haveRev,headRev,ourLock,otherLock,otherOpen,otherAction,otherChange,unresolved,client,user";

/// Maximum pending/shelved changelists requested per workspace poll (`p4 changes -m`).
pub const MAX_CHANGES_LIMIT: &str = "200";

#[derive(Debug, Clone, Default)]
pub struct P4Scope {
    pub p4port: Option<String>,
    pub p4user: Option<String>,
    pub p4client: Option<String>,
    pub cwd: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct P4Output {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl P4Output {
    pub fn success(&self) -> bool {
        self.exit_code == 0
    }
}

/// Abstraction over executing `p4` so all CLI & store flows are 100% unit-testable without a live Helix server.
pub trait P4Runner: Send + Sync {
    fn run_raw(
        &self,
        scope: &P4Scope,
        args: &[String],
        stdin_data: Option<&str>,
        tier: CommandTier,
    ) -> Result<P4Output>;
}

#[derive(Debug, Clone)]
pub struct SystemP4Runner {
    pub p4_bin: String,
}

impl Default for SystemP4Runner {
    fn default() -> Self {
        let p4_bin = std::env::var("PX_P4_BIN")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "p4".to_string());
        Self { p4_bin }
    }
}

impl P4Runner for SystemP4Runner {
    fn run_raw(
        &self,
        scope: &P4Scope,
        args: &[String],
        stdin_data: Option<&str>,
        _tier: CommandTier,
    ) -> Result<P4Output> {
        let mut cmd = Command::new(&self.p4_bin);
        if let Some(ref port) = scope.p4port {
            if !port.is_empty() {
                cmd.arg("-p").arg(port);
            }
        }
        if let Some(ref user) = scope.p4user {
            if !user.is_empty() {
                cmd.arg("-u").arg(user);
            }
        }
        if let Some(ref client) = scope.p4client {
            if !client.is_empty() {
                cmd.arg("-c").arg(client);
            }
        }
        cmd.args(args);
        if let Some(ref cwd) = scope.cwd {
            if cwd.exists() {
                cmd.current_dir(cwd);
                // Forward ticket/trust/charset settings from workspace `.p4config` directly so
                // `px` works even when `P4CONFIG` is unset in the shell or registry.
                for (k, v) in p4config_env_overrides(cwd) {
                    cmd.env(k, v);
                }
            }
        }

        if let Some(input) = stdin_data {
            cmd.stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let mut child = cmd
                .spawn()
                .with_context(|| format!("failed to launch `{}`", self.p4_bin))?;
            if let Some(mut stdin) = child.stdin.take() {
                stdin.write_all(input.as_bytes())?;
            }
            let out = child.wait_with_output()?;
            Ok(P4Output {
                exit_code: out.status.code().unwrap_or(1),
                stdout: String::from_utf8_lossy(&out.stdout).to_string(),
                stderr: String::from_utf8_lossy(&out.stderr).to_string(),
            })
        } else {
            let out = cmd
                .output()
                .with_context(|| format!("failed to launch `{}`", self.p4_bin))?;
            Ok(P4Output {
                exit_code: out.status.code().unwrap_or(1),
                stdout: String::from_utf8_lossy(&out.stdout).to_string(),
                stderr: String::from_utf8_lossy(&out.stderr).to_string(),
            })
        }
    }
}

/// Deterministic mock runner for offline unit & integration tests.
#[derive(Debug, Default)]
pub struct MockP4Runner {
    pub responses: HashMap<String, P4Output>,
}

impl MockP4Runner {
    pub fn with_response(mut self, key: impl Into<String>, stdout: impl Into<String>) -> Self {
        self.responses.insert(
            key.into(),
            P4Output {
                exit_code: 0,
                stdout: stdout.into(),
                stderr: String::new(),
            },
        );
        self
    }

    pub fn with_error(
        mut self,
        key: impl Into<String>,
        exit_code: i32,
        stderr: impl Into<String>,
    ) -> Self {
        self.responses.insert(
            key.into(),
            P4Output {
                exit_code,
                stdout: String::new(),
                stderr: stderr.into(),
            },
        );
        self
    }
}

impl P4Runner for MockP4Runner {
    fn run_raw(
        &self,
        _scope: &P4Scope,
        args: &[String],
        _stdin_data: Option<&str>,
        _tier: CommandTier,
    ) -> Result<P4Output> {
        let joined = args.join(" ");
        if let Some(resp) = self.responses.get(&joined) {
            return Ok(resp.clone());
        }
        // Try prefix matching on subcommand (ignoring -ztag / -Mj)
        let stripped: Vec<&str> = args
            .iter()
            .map(|s| s.as_str())
            .filter(|s| *s != "-ztag" && *s != "-Mj")
            .collect();
        let stripped_key = stripped.join(" ");
        if let Some(resp) = self.responses.get(&stripped_key) {
            return Ok(resp.clone());
        }
        if let Some(first) = stripped.first() {
            if let Some(resp) = self.responses.get(*first) {
                return Ok(resp.clone());
            }
        }
        Err(anyhow!("MockP4Runner: no mock configured for `{joined}`"))
    }
}

/// High-level typed P4 client wrapping any `P4Runner`.
pub struct P4Client<'a> {
    pub runner: &'a dyn P4Runner,
    pub scope: P4Scope,
}

impl<'a> P4Client<'a> {
    pub fn new(runner: &'a dyn P4Runner, scope: P4Scope) -> Self {
        Self { runner, scope }
    }

    pub fn run_ztag(&self, args: &[&str], tier: CommandTier) -> Result<Vec<ZTagRecord>> {
        let mut full_args = vec!["-ztag".to_string()];
        full_args.extend(args.iter().map(|s| s.to_string()));
        let out = self.runner.run_raw(&self.scope, &full_args, None, tier)?;
        if !out.success() && out.stdout.trim().is_empty() {
            let msg = out.stderr.trim();
            // P4 returns non-zero or stderr for benign empty results like "File(s) not opened"
            if is_benign_empty_message(msg) {
                return Ok(Vec::new());
            }
            return Err(anyhow!("p4 {} failed: {}", args.join(" "), msg));
        }
        let mj_errs = ztag::extract_mj_errors(&out.stdout);
        if !mj_errs.is_empty() {
            let joined = mj_errs.join("; ");
            if is_benign_empty_message(&joined) {
                return Ok(Vec::new());
            }
            return Err(anyhow!("p4 {} error: {}", args.join(" "), joined));
        }
        Ok(ztag::parse_ztag_auto(&out.stdout))
    }

    pub fn info(&self) -> Result<P4Info> {
        let recs = self.run_ztag(&["info"], CommandTier::Read)?;
        ztag::records_to_info(&recs)
            .ok_or_else(|| anyhow!("p4 info returned no client/server info"))
    }

    pub fn pending_changes(&self, client: &str) -> Result<Vec<PendingChangelist>> {
        let recs = self.run_ztag(
            &[
                "changes",
                "-s",
                "pending",
                "-c",
                client,
                "-m",
                MAX_CHANGES_LIMIT,
                "-l",
            ],
            CommandTier::Read,
        )?;
        Ok(ztag::records_to_pending_cls(&recs))
    }

    pub fn shelved_changes(&self, client: &str) -> Result<Vec<PendingChangelist>> {
        let recs = self.run_ztag(
            &[
                "changes",
                "-s",
                "shelved",
                "-c",
                client,
                "-m",
                MAX_CHANGES_LIMIT,
                "-l",
            ],
            CommandTier::Read,
        )?;
        Ok(ztag::records_to_pending_cls(&recs))
    }

    pub fn opened_client(&self, client: &str) -> Result<Vec<OpenedFile>> {
        // Use fstat -Ro -Op -T <fields> when scoped to client to capture locks, otherOpens, have/head revs, local path
        let pattern = format!("//{client}/...");
        let recs = self.run_ztag(
            &["fstat", "-Ro", "-Op", "-T", FSTAT_OPENED_FIELDS, &pattern],
            CommandTier::Read,
        )?;
        if !recs.is_empty() {
            return Ok(ztag::records_to_opened_files(&recs));
        }
        let recs = self.run_ztag(&["opened", "-c", "default"], CommandTier::Read)?;
        Ok(ztag::records_to_opened_files(&recs))
    }

    pub fn opened_all(&self, paths: &[String]) -> Result<Vec<OpenedFile>> {
        let mut args: Vec<&str> = vec!["opened", "-a"];
        for p in paths {
            args.push(p.as_str());
        }
        let recs = self.run_ztag(&args, CommandTier::Read)?;
        Ok(ztag::records_to_opened_files(&recs))
    }

    pub fn fstat_paths(&self, paths: &[String]) -> Result<Vec<OpenedFile>> {
        let mut args: Vec<&str> = vec!["fstat", "-Op", "-T", FSTAT_OPENED_FIELDS];
        for p in paths {
            args.push(p.as_str());
        }
        let recs = self.run_ztag(&args, CommandTier::Read)?;
        Ok(ztag::records_to_opened_files(&recs))
    }

    pub fn reconcile_preview(&self, paths: &[String]) -> Result<Vec<ReconcileItem>> {
        let mut args: Vec<&str> = vec!["reconcile", "-n"];
        if paths.is_empty() {
            args.push("...");
        } else {
            for p in paths {
                args.push(p.as_str());
            }
        }
        let recs = self.run_ztag(&args, CommandTier::DryRun)?;
        Ok(ztag::records_to_reconcile_items(&recs))
    }

    pub fn describe_shelved(&self, cl_numbers: &[i64]) -> Result<Vec<ShelvedFile>> {
        if cl_numbers.is_empty() {
            return Ok(Vec::new());
        }
        let owned: Vec<String> = cl_numbers.iter().map(|n| n.to_string()).collect();
        let mut args: Vec<&str> = vec!["describe", "-S", "-s"];
        for s in &owned {
            args.push(s.as_str());
        }
        let recs = self.run_ztag(&args, CommandTier::Read)?;
        Ok(ztag::records_to_shelved_files(&recs))
    }

    pub fn create_pending_cl(&self, client: &str, user: &str, description: &str) -> Result<i64> {
        let indented_desc = description
            .lines()
            .map(|l| format!("\t{l}"))
            .collect::<Vec<_>>()
            .join("\n");
        let spec = format!(
            "Change:\tnew\n\nClient:\t{client}\n\nUser:\t{user}\n\nStatus:\tnew\n\nDescription:\n{indented_desc}\n"
        );
        let args = vec!["change".to_string(), "-i".to_string()];
        let out = self
            .runner
            .run_raw(&self.scope, &args, Some(&spec), CommandTier::Write)?;
        if !out.success() {
            return Err(anyhow!(
                "p4 change -i failed: {} {}",
                out.stderr.trim(),
                out.stdout.trim()
            ));
        }
        ztag::parse_created_cl_number(&out.stdout)
            .ok_or_else(|| anyhow!("could not parse CL number from: {}", out.stdout.trim()))
    }

    pub fn revert_unchanged(&self, cl_number: Option<i64>, dry_run: bool) -> Result<P4Output> {
        let mut args = vec!["revert".to_string(), "-a".to_string()];
        if dry_run {
            args.push("-n".to_string());
        }
        if let Some(cl) = cl_number {
            args.push("-c".to_string());
            args.push(cl.to_string());
        }
        let tier = if dry_run {
            CommandTier::DryRun
        } else {
            CommandTier::Write
        };
        self.runner.run_raw(&self.scope, &args, None, tier)
    }

    pub fn shelve_cl(&self, cl_number: i64, force_replace: bool) -> Result<P4Output> {
        let mut args = vec!["shelve".to_string()];
        if force_replace {
            args.push("-r".to_string());
        }
        args.push("-c".to_string());
        args.push(cl_number.to_string());
        let out = self
            .runner
            .run_raw(&self.scope, &args, None, CommandTier::Write)?;
        if !out.success() {
            return Err(anyhow!(
                "p4 shelve -c {cl_number} failed: {} {}",
                out.stderr.trim(),
                out.stdout.trim()
            ));
        }
        Ok(out)
    }

    pub fn unshelve_cl(&self, src_cl: i64, target_cl: Option<i64>) -> Result<P4Output> {
        let mut args = vec![
            "unshelve".to_string(),
            "-s".to_string(),
            src_cl.to_string(),
        ];
        if let Some(dst) = target_cl {
            args.push("-c".to_string());
            args.push(dst.to_string());
        }
        let out = self
            .runner
            .run_raw(&self.scope, &args, None, CommandTier::Write)?;
        if !out.success() {
            return Err(anyhow!(
                "p4 unshelve -s {src_cl} failed: {} {}",
                out.stderr.trim(),
                out.stdout.trim()
            ));
        }
        Ok(out)
    }

    pub fn describe_diff(&self, cl_number: i64, shelved: bool) -> Result<String> {
        let mut args = vec!["describe".to_string(), "-du".to_string(), "-dl".to_string()];
        if shelved {
            args.push("-S".to_string());
        }
        args.push(cl_number.to_string());
        let out = self
            .runner
            .run_raw(&self.scope, &args, None, CommandTier::Read)?;
        if !out.success() && out.stdout.trim().is_empty() {
            return Err(anyhow!("p4 describe failed: {}", out.stderr.trim()));
        }
        Ok(out.stdout)
    }

    pub fn diff_files(&self, paths: &[String]) -> Result<String> {
        let mut args = vec!["diff".to_string(), "-du".to_string(), "-dl".to_string()];
        args.extend(paths.iter().cloned());
        let out = self
            .runner
            .run_raw(&self.scope, &args, None, CommandTier::Read)?;
        if !out.success() && out.stdout.trim().is_empty() {
            let msg = out.stderr.trim();
            if is_benign_empty_message(msg) {
                return Ok(String::new());
            }
            return Err(anyhow!("p4 diff -du failed: {msg}"));
        }
        Ok(out.stdout)
    }

    pub fn print_file(&self, rev_spec: &str) -> Result<String> {
        let args = vec!["print".to_string(), "-q".to_string(), rev_spec.to_string()];
        let out = self
            .runner
            .run_raw(&self.scope, &args, None, CommandTier::Read)?;
        if !out.success() && out.stdout.is_empty() {
            let msg = out.stderr.trim();
            if is_benign_empty_message(msg) {
                return Ok(String::new());
            }
            return Err(anyhow!("p4 print -q {rev_spec} failed: {msg}"));
        }
        Ok(out.stdout)
    }

    /// Compute `(added, deleted)` line counts via read-only `p4 diff -ds` in batches of 40.
    pub fn diff_summary_stats(&self, paths: &[String]) -> Result<HashMap<String, (usize, usize)>> {
        let mut stats = HashMap::new();
        for chunk in paths.chunks(40) {
            if chunk.is_empty() {
                continue;
            }
            let mut args = vec!["diff".to_string(), "-ds".to_string(), "-dl".to_string()];
            args.extend(chunk.iter().cloned());
            let out = self
                .runner
                .run_raw(&self.scope, &args, None, CommandTier::Read)?;
            if !out.success() && out.stdout.trim().is_empty() {
                let msg = out.stderr.trim();
                if is_benign_empty_message(msg) {
                    continue;
                }
                return Err(anyhow!("p4 diff -ds failed: {msg}"));
            }
            parse_diff_summary_stats(&out.stdout, &mut stats);
        }
        Ok(stats)
    }

    pub fn where_path(&self, local_or_depot: &Path) -> Result<Option<String>> {
        let p_str = local_or_depot.to_string_lossy().to_string();
        let recs = self.run_ztag(&["where", &p_str], CommandTier::Read)?;
        Ok(recs.first().and_then(|r| r.get("depotFile").cloned()))
    }
}

pub fn is_benign_empty_message(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("not opened on this client")
        || lower.contains("file(s) not opened anywhere")
        || lower.contains("file(s) not opened")
        || lower.contains("no file(s) to reconcile")
        || lower.contains("no file(s) to revert")
        || lower.contains("no such file(s)")
        || lower.contains("not in client view")
}

/// Parse `p4 diff -ds` plain output into `(added, deleted)` per depot path.
pub fn parse_diff_summary_stats(output: &str, out: &mut HashMap<String, (usize, usize)>) {
    let mut current_depot: Option<String> = None;
    for raw in output.lines() {
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix("==== ") {
            let body = rest.strip_suffix(" ====").unwrap_or(rest);
            let depot_rev = body.split(" - ").next().unwrap_or(body).trim();
            let depot = depot_rev
                .rsplit_once('#')
                .map(|(d, _)| d)
                .unwrap_or(depot_rev)
                .to_string();
            if !depot.is_empty() {
                out.entry(depot.clone()).or_insert((0, 0));
                current_depot = Some(depot);
            }
            continue;
        }
        let Some(ref depot) = current_depot else {
            continue;
        };
        let parts: Vec<&str> = line.split_whitespace().collect();
        // Formats:
        // "add 3 chunks 4 lines"
        // "deleted 1 chunks 2 lines"
        // "changed 2 chunks 3 / 5 lines"  (3 deleted, 5 added)
        if parts.len() >= 4 && parts[0] == "add" && parts[2].starts_with("chunk") {
            if let Ok(added) = parts[3].parse::<usize>() {
                let entry = out.entry(depot.clone()).or_insert((0, 0));
                entry.0 += added;
            }
        } else if parts.len() >= 4 && parts[0] == "deleted" && parts[2].starts_with("chunk") {
            if let Ok(deleted) = parts[3].parse::<usize>() {
                let entry = out.entry(depot.clone()).or_insert((0, 0));
                entry.1 += deleted;
            }
        } else if parts.len() >= 6
            && parts[0] == "changed"
            && parts[2].starts_with("chunk")
            && parts[4] == "/"
        {
            let del = parts[3].parse::<usize>().unwrap_or(0);
            let add = parts[5].parse::<usize>().unwrap_or(0);
            let entry = out.entry(depot.clone()).or_insert((0, 0));
            entry.0 += add;
            entry.1 += del;
        }
    }
}

/// Classify an arbitrary `p4` command's args into a safety tier.
pub fn classify_p4_command(args: &[String]) -> (String, CommandTier) {
    let mut subcmd = String::new();
    let mut flags: Vec<&str> = Vec::new();
    let mut positional: Vec<&str> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if subcmd.is_empty() {
            if a.starts_with('-') {
                // Global flags that take a value: -p, -u, -c, -d, -H, -C, -L, -Q
                if matches!(a, "-p" | "-u" | "-c" | "-d" | "-H" | "-C" | "-L" | "-Q" | "-M") {
                    i += 2;
                    continue;
                }
                i += 1;
                continue;
            }
            subcmd = a.to_ascii_lowercase();
        } else if a.starts_with('-') {
            flags.push(a);
        } else {
            positional.push(a);
        }
        i += 1;
    }

    let has_dry_run = flags.iter().any(|f| *f == "-n" || f.contains('n'));
    let has_broad_wildcard = positional.is_empty()
        || positional.iter().any(|p| *p == "..." || p.ends_with("/...") || p.ends_with("\\..."));

    let tier = match subcmd.as_str() {
        "info" | "status" | "opened" | "fstat" | "changes" | "describe" | "diff" | "diff2"
        | "print" | "where" | "have" | "files" | "dirs" | "clients" | "workspaces" | "streams"
        | "filelog" | "annotate" | "set" | "help" | "version" | "login" => CommandTier::Read,
        "reconcile" | "clean" => {
            if has_dry_run {
                CommandTier::DryRun
            } else if has_broad_wildcard {
                CommandTier::HumanGated
            } else {
                CommandTier::Write
            }
        }
        "sync" => {
            if has_dry_run {
                CommandTier::DryRun
            } else {
                CommandTier::HumanGated
            }
        }
        "submit" | "obliterate" | "admin" | "protect" | "triggers" | "typemap" => {
            CommandTier::HumanGated
        }
        "revert" => {
            if has_dry_run {
                CommandTier::DryRun
            } else if flags.iter().any(|f| *f == "-k") {
                CommandTier::HumanGated
            } else {
                CommandTier::Write
            }
        }
        "edit" | "add" | "delete" | "move" | "rename" | "reopen" | "change" | "shelve"
        | "unshelve" | "lock" | "unlock" | "resolve" | "integrate" | "copy" | "merge" => {
            CommandTier::Write
        }
        _ => CommandTier::HumanGated,
    };

    (subcmd, tier)
}

/// Extract non-scope Perforce settings (like `P4TICKETS` and `P4TRUST`) from the workspace's
/// `.p4config` so `p4` subprocesses authenticate reliably even when `P4CONFIG` is unset.
pub(crate) fn p4config_env_overrides(cwd: &Path) -> Vec<(&'static str, String)> {
    const FORWARDED_KEYS: &[&str] = &[
        "P4TICKETS",
        "P4TRUST",
        "P4CHARSET",
        "P4IGNORE",
        "P4ENVIRO",
    ];
    let Some(cfg) = crate::config::discover_p4config(cwd) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for &key in FORWARDED_KEYS {
        if let Some(val) = cfg.values.get(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                out.push((key, trimmed.to_string()));
            }
        }
    }
    out
}

#[cfg(test)]
mod p4config_env_tests {
    use super::*;
    use std::fs;
    use std::sync::Mutex;

    struct RecordingP4Runner {
        calls: Mutex<Vec<Vec<String>>>,
        stdout: String,
    }

    impl RecordingP4Runner {
        fn new(stdout: impl Into<String>) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                stdout: stdout.into(),
            }
        }

        fn calls(&self) -> Vec<Vec<String>> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl P4Runner for RecordingP4Runner {
        fn run_raw(
            &self,
            _scope: &P4Scope,
            args: &[String],
            _stdin_data: Option<&str>,
            _tier: CommandTier,
        ) -> Result<P4Output> {
            self.calls.lock().unwrap().push(args.to_vec());
            Ok(P4Output {
                exit_code: 0,
                stdout: self.stdout.clone(),
                stderr: String::new(),
            })
        }
    }

    #[test]
    fn extracts_p4tickets_and_trust_from_p4config() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("Game").join("Source");
        fs::create_dir_all(&nested).unwrap();
        fs::write(
            dir.path().join(".p4config"),
            "P4PORT=127.0.0.1:16667\nP4USER=alex\nP4CLIENT=ws\nP4TICKETS=/tmp/p4tickets\nP4TRUST=/tmp/p4trust\n",
        )
        .unwrap();

        let overrides = p4config_env_overrides(&nested);
        assert_eq!(
            overrides,
            vec![
                ("P4TICKETS", "/tmp/p4tickets".to_string()),
                ("P4TRUST", "/tmp/p4trust".to_string()),
            ]
        );
    }

    #[test]
    fn opened_client_and_fstat_paths_pass_field_limit_with_all_required_fields() {
        let fields: Vec<&str> = FSTAT_OPENED_FIELDS.split(',').collect();
        for required in [
            "depotFile",
            "clientFile",
            "path",
            "action",
            "change",
            "type",
            "headType",
            "rev",
            "haveRev",
            "headRev",
            "ourLock",
            "otherLock",
            "otherOpen",
            "otherAction",
            "otherChange",
            "unresolved",
            "client",
            "user",
        ] {
            assert!(
                fields.contains(&required),
                "FSTAT_OPENED_FIELDS missing required field `{required}`"
            );
        }

        let runner = RecordingP4Runner::new(
            "... depotFile //Game/main/Foo.cpp\n... clientFile //ws_combat/Foo.cpp\n... action edit\n... change 101\n... type text\n... haveRev 3\n... headRev 4\n... otherOpen0 maya@ws_other\n... otherAction0 edit\n... otherChange0 102\n\n",
        );
        let client = P4Client::new(&runner, P4Scope::default());

        let opened = client.opened_client("ws_combat").unwrap();
        assert_eq!(opened.len(), 1);
        assert_eq!(opened[0].other_opens.len(), 1);
        assert_eq!(opened[0].other_opens[0].change.as_deref(), Some("102"));

        let fstats = client
            .fstat_paths(&["//Game/main/Foo.cpp".to_string()])
            .unwrap();
        assert_eq!(fstats.len(), 1);

        let calls = runner.calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[0],
            vec![
                "-ztag",
                "fstat",
                "-Ro",
                "-Op",
                "-T",
                FSTAT_OPENED_FIELDS,
                "//ws_combat/...",
            ]
        );
        assert_eq!(
            calls[1],
            vec![
                "-ztag",
                "fstat",
                "-Op",
                "-T",
                FSTAT_OPENED_FIELDS,
                "//Game/main/Foo.cpp",
            ]
        );
    }

    #[test]
    fn pending_and_shelved_changes_pass_max_limit_and_client() {
        let runner = RecordingP4Runner::new("");
        let client = P4Client::new(&runner, P4Scope::default());

        let _ = client.pending_changes("ws_combat").unwrap();
        let _ = client.shelved_changes("ws_combat").unwrap();

        let calls = runner.calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[0],
            vec![
                "-ztag",
                "changes",
                "-s",
                "pending",
                "-c",
                "ws_combat",
                "-m",
                MAX_CHANGES_LIMIT,
                "-l",
            ]
        );
        assert_eq!(
            calls[1],
            vec![
                "-ztag",
                "changes",
                "-s",
                "shelved",
                "-c",
                "ws_combat",
                "-m",
                MAX_CHANGES_LIMIT,
                "-l",
            ]
        );
        assert_eq!(MAX_CHANGES_LIMIT, "200");
    }
}
