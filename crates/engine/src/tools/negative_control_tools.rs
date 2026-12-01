//! A check that has never failed proves little. `build_check_negative_control` takes the
//! project's own test command and shows it can fail: it copies the project (std::fs only, the live
//! tree is fingerprinted before and after to prove it didn't change), runs the tests on the copy
//! as a baseline that must pass, applies one declared text mutation to the copy, and runs the
//! tests again. A failing rerun means the tests caught the change; a passing one means they have
//! no teeth for it. Anything else (no test runner, no tests, a mutation that did nothing or that
//! no longer builds, a timeout) is "could not run", which is never counted as covered. Ids follow
//! docs/tool-ids.md.

use super::artifact_tools::fresh_temp_dir;
use super::interaction_tools::{inbox, workspace_of};
use crate::tool::{Ctx, Effects, Requires, ToolOutput, ToolSpec, Toolset, parse_params, schema_of};
use crate::toolchains::{self, Toolchain};
use craft_anything_evidence::{ErrorCode, ToolError, sha256_hex};
use craft_anything_platform::cancel::CancelToken;
use craft_anything_platform::process::Process;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

/// Most files and folders a project may have to be copied (and fingerprinted).
const MAX_ENTRIES: usize = 50_000;
/// Most bytes of files a project may have to be copied.
const MAX_BYTES: u64 = 1024 * 1024 * 1024;
/// Largest file a mutation reads.
const MAX_MUTATED_FILE: u64 = 8 * 1024 * 1024;
/// Output kept from a test run (its tail, where failures are).
const OUTPUT_TAIL: usize = 4 * 1024;

pub fn specs() -> Vec<ToolSpec> {
    vec![ToolSpec {
        id: "build_check_negative_control",
        title: "Prove the tests can fail",
        summary: "Show the project's own tests can fail: copy the project, run its tests on the copy (they must pass), change one piece of text in one file of the copy, and run them again. Reports `caught` (the tests failed, so they guard that text), `not_caught` (they still passed: the check has no teeth for it) or `could_not_run` (with the reason: no tests, a failing baseline, a change that did nothing or broke the build, a timeout…), which is never coverage. The project itself is never touched, and the result says whether it was verified unchanged.",
        beginner: "Checks that the project's tests really notice a deliberate break.",
        toolset: Toolset::Build,
        effects: Effects::LAUNCHES_PROCESS.union(Effects::WRITES_FILESYSTEM).union(Effects::EXECUTES_FOREIGN_CODE),
        requires: Requires::Nothing,
        input_schema: schema_of::<NegativeControlParams>,
        run: build_check_negative_control,
    }]
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NegativeControlParams {
    /// The file to change in the copy, relative to the project (the app folder), e.g. `src/lib.rs`.
    pub file: String,
    /// Exact text to replace; it must appear exactly once in the file.
    pub find: String,
    /// What it becomes: a change the tests should notice.
    pub replace: String,
    /// Time limit in seconds for each run of the tests or the build (default 600, at most 7200).
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

/// Why a control could not give a verdict, or a failure of the tool itself (a stop request).
enum Fail {
    Could(&'static str, String),
    Tool(ToolError),
}

impl From<ToolError> for Fail {
    fn from(e: ToolError) -> Fail {
        Fail::Tool(e)
    }
}

fn could(reason: &'static str, why: impl Into<String>) -> Fail {
    Fail::Could(reason, why.into())
}

/// What one run of the project's tests (or build) came to.
struct Step {
    code: Option<i32>,
    passed: bool,
    tail: String,
}

fn build_check_negative_control(ctx: &mut Ctx<'_>, params: Value) -> Result<ToolOutput, ToolError> {
    let p: NegativeControlParams = parse_params(params)?;
    let ws = inbox(ctx).as_ref().and_then(workspace_of).ok_or_else(|| {
        ToolError::new(ErrorCode::FeatureMissing, "This tool works only while a project is being built.")
            .with_remediation("Start a build (rebuild_start or the app), then use it from the builder.")
    })?;
    ctx.report(None, "Proving the tests can fail");
    negative_control(&ws.app_dir(), &p, &ctx.cancel).map(ToolOutput::Value)
}

/// The whole control on the project in `app`. `cancel` stops a running program.
fn negative_control(app: &Path, p: &NegativeControlParams, cancel: &CancelToken) -> Result<Value, ToolError> {
    let mut copy_dir = None;
    let mut report = json!({"file": p.file});
    let (result, before) = match tree(app) {
        Ok((entries, fingerprint)) => (run_control(app, &entries, p, cancel, &mut copy_dir, &mut report), Some(fingerprint)),
        Err(fail) => (Err(fail), None),
    };
    if let Some(dir) = &copy_dir {
        // Best effort: a folder left in the temp area is harmless, and the verdict stands.
        let _ = std::fs::remove_dir_all(dir);
    }
    // The live project must be exactly as it was, whatever the verdict was.
    let unchanged = before.and_then(|a| tree(app).ok().map(|(_, b)| a == b));
    let (verdict, reason, why) = match result {
        Err(Fail::Tool(e)) => return Err(e),
        Ok(verdict) if unchanged == Some(true) => (verdict, None, None),
        Ok(_) => {
            ("could_not_run", Some("live_tree_changed"), Some("The project's files changed while the control ran, so its result can't be trusted.".to_string()))
        }
        Err(Fail::Could(reason, why)) => ("could_not_run", Some(reason), Some(why)),
    };
    report["verdict"] = json!(verdict);
    report["covered"] = json!(verdict == "caught");
    report["reason"] = json!(reason);
    report["why"] = json!(why);
    report["live_tree_unchanged"] = json!(unchanged);
    Ok(report)
}

/// Copy, baseline, mutate, rerun. Details for the report go into `report` as they become known.
fn run_control(
    app: &Path,
    entries: &[Entry],
    p: &NegativeControlParams,
    cancel: &CancelToken,
    copy_dir: &mut Option<PathBuf>,
    report: &mut Value,
) -> Result<&'static str, Fail> {
    let tool = toolchains::found_in(app).ok_or_else(|| could("no_toolchain", "Craft Anything doesn't know how to test this kind of project."))?;
    report["toolchain"] = json!(tool.name);
    report["command"] = json!(tool.test.join(" "));
    if tool.test.is_empty() {
        return Err(could("no_tests", format!("{} has no test command.", tool.name)));
    }
    if let Some(name) = &tool.test_script {
        let script = crate::outputs::npm_script(app, name).unwrap_or_default();
        if script.is_empty() || tool.no_tests.iter().any(|n| n == script.trim()) {
            return Err(could("no_tests", format!("package.json has no `{name}` script to run.")));
        }
    }
    if p.find.is_empty() || p.find == p.replace {
        return Err(could("mutation_no_effect", "The change must replace some text with different text."));
    }
    let limit = Duration::from_secs(p.timeout_secs.unwrap_or(600).clamp(1, 7200));
    let root = fresh_temp_dir("craft-anything-control").map_err(|e| could("copy_failed", e.message))?;
    *copy_dir = Some(root.clone());
    let copy = root.join("project");
    copy_tree(app, &copy, entries)?;
    report["copied_entries"] = json!(entries.len());

    let baseline = run_step(&copy, tool, &tool.test, limit, cancel)?;
    report["baseline"] = json!({"exit_code": baseline.code, "passed": baseline.passed});
    if !baseline.passed {
        return Err(match says_no_tests(tool, &baseline.tail) {
            true => could("no_tests", "The tests ran nothing."),
            false => could("baseline_failed", format!("The tests fail before any change, so a failure afterwards proves nothing:\n{}", baseline.tail)),
        });
    }
    if ran_zero_tests(&baseline.tail) {
        return Err(could("no_tests", "The tests passed but ran no test."));
    }

    let occurrences = mutate(&copy, p)?;
    report["occurrences"] = json!(occurrences);
    // A change that no longer builds fails every test run, so it says nothing about the tests.
    if !tool.build.is_empty() {
        let built = run_step(&copy, tool, &tool.build, limit, cancel)?;
        if !built.passed {
            return Err(could("mutation_breaks_build", format!("The changed project doesn't build, so the tests failing proves nothing:\n{}", built.tail)));
        }
    }
    let mutated = run_step(&copy, tool, &tool.test, limit, cancel)?;
    report["mutated"] = json!({"exit_code": mutated.code, "passed": mutated.passed, "output_tail": mutated.tail});
    if mutated.passed {
        return Ok("not_caught");
    }
    if says_no_tests(tool, &mutated.tail) {
        return Err(could("no_tests", "The tests ran nothing after the change."));
    }
    Ok("caught")
}

/// Whether the output says no test ran, in the words the toolchain's catalogue lists.
fn says_no_tests(tool: &Toolchain, text: &str) -> bool {
    tool.test_script.is_none() && tool.no_tests.iter().any(|n| text.contains(n.as_str()))
}

/// Whether a run that passed ran no test: Rust's `running 0 tests` everywhere, or a Go package
/// listing with no test files.
fn ran_zero_tests(text: &str) -> bool {
    let counts: Vec<u64> = text.lines().filter_map(|l| l.trim().strip_prefix("running ")?.split_whitespace().next()?.parse().ok()).collect();
    (!counts.is_empty() && counts.iter().all(|c| *c == 0)) || (text.contains("[no test files]") && !text.lines().any(|l| l.starts_with("ok ")))
}

/// Run one command of the toolchain in the copy. A missing runner (126/127 or an unavailable
/// program) and a time-out are "could not run"; a stop request is passed on.
fn run_step(copy: &Path, tool: &Toolchain, command: &[String], limit: Duration, cancel: &CancelToken) -> Result<Step, Fail> {
    let (program, args) = tool.command(copy, command).ok_or_else(|| could("no_tests", format!("{} has no such command.", tool.name)))?;
    let cancel = cancel.clone();
    let out = Process::new(&program)
        .args(&args)
        .cwd(copy)
        // The catalogue's "no tests" markers are English.
        .env("LC_ALL", "C")
        .timeout(limit)
        .stdout_cap(4 * 1024 * 1024)
        .stderr_cap(4 * 1024 * 1024)
        .cancel_when(move || cancel.is_cancelled())
        .label("the project's tests")
        .run();
    let out = match out {
        Ok(o) => o,
        Err(e) if e.code == ErrorCode::Cancelled => return Err(Fail::Tool(e)),
        Err(e) if e.code == ErrorCode::TimedOut => return Err(could("timed_out", e.message)),
        Err(e) => return Err(could("runner_missing", e.message)),
    };
    if matches!(out.code, Some(126 | 127)) {
        return Err(could("runner_missing", format!("`{}` could not be started (exit {}).", command.join(" "), out.code.unwrap_or_default())));
    }
    let text = format!("{}{}", out.stdout_end_text(), out.stderr_end_text());
    Ok(Step { code: out.code, passed: out.success, tail: tail(&text) })
}

fn tail(s: &str) -> String {
    let mut start = s.len().saturating_sub(OUTPUT_TAIL);
    while !s.is_char_boundary(start) {
        start += 1;
    }
    s.get(start..).unwrap_or_default().to_string()
}

/// Apply the mutation to the copy's file; how many times the text was there (always 1 on success).
fn mutate(copy: &Path, p: &NegativeControlParams) -> Result<usize, Fail> {
    let rel = Path::new(&p.file);
    if p.file.is_empty() || rel.is_absolute() || rel.components().any(|c| !matches!(c, Component::Normal(_))) {
        return Err(could("bad_file", "The file must be a path inside the project, without `..`."));
    }
    let path = copy.join(rel);
    let meta = std::fs::symlink_metadata(&path).map_err(|e| could("bad_file", format!("{}: {e}", p.file)))?;
    if !meta.is_file() || meta.len() > MAX_MUTATED_FILE {
        return Err(could("bad_file", format!("{} isn't a regular text file of a size that can be changed.", p.file)));
    }
    let text = std::fs::read_to_string(&path).map_err(|e| could("bad_file", format!("{} isn't readable text: {e}", p.file)))?;
    let n = text.matches(p.find.as_str()).count();
    if n != 1 {
        let why = if n == 0 { "isn't in" } else { "appears more than once in" };
        return Err(could("mutation_no_effect", format!("The text to replace {why} {}; it must appear exactly once.", p.file)));
    }
    std::fs::write(&path, text.replacen(p.find.as_str(), &p.replace, 1)).map_err(|e| could("copy_failed", format!("{}: {e}", p.file)))?;
    Ok(n)
}

/// One file, folder or link of the project, read without following links.
struct Entry {
    rel: PathBuf,
    kind: Kind,
    len: u64,
    modified: u128,
}

enum Kind {
    Dir,
    File,
    Link(PathBuf),
}

/// Every entry of the project except `.git`, parents before children, with a fingerprint of
/// what it holds: each path, kind, size, modification time and link target. Files aren't read, so
/// a fingerprint is cheap, and an edit that keeps size and time is the one thing it can't see.
fn tree(root: &Path) -> Result<(Vec<Entry>, String), Fail> {
    let mut entries = Vec::new();
    let mut bytes = 0u64;
    let mut stack = vec![PathBuf::new()];
    while let Some(dir) = stack.pop() {
        let abs = root.join(&dir);
        let read = std::fs::read_dir(&abs).map_err(|e| could("project_unreadable", format!("{}: {e}", abs.display())))?;
        for item in read {
            let item = item.map_err(|e| could("project_unreadable", format!("{}: {e}", abs.display())))?;
            let name = item.file_name();
            if name == ".git" {
                continue;
            }
            let rel = dir.join(&name);
            let meta = std::fs::symlink_metadata(item.path()).map_err(|e| could("project_unreadable", format!("{}: {e}", rel.display())))?;
            let kind = if meta.is_dir() {
                Kind::Dir
            } else if meta.is_file() {
                Kind::File
            } else if meta.is_symlink() {
                Kind::Link(std::fs::read_link(item.path()).map_err(|e| could("project_unreadable", format!("{}: {e}", rel.display())))?)
            } else {
                continue;
            };
            if matches!(kind, Kind::Dir) {
                stack.push(rel.clone());
            }
            bytes = bytes.saturating_add(if matches!(kind, Kind::File) { meta.len() } else { 0 });
            if entries.len() >= MAX_ENTRIES || bytes > MAX_BYTES {
                return Err(could("project_too_large", format!("The project has more than {MAX_ENTRIES} files or {} MiB to copy.", MAX_BYTES >> 20)));
            }
            let modified = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos());
            entries.push(Entry { rel, kind, len: meta.len(), modified });
        }
    }
    entries.sort_by(|a, b| a.rel.cmp(&b.rel));
    let mut lines = String::new();
    for e in &entries {
        let kind = match &e.kind {
            Kind::Dir => "d".to_string(),
            Kind::File => "f".to_string(),
            Kind::Link(to) => format!("l:{}", to.display()),
        };
        lines.push_str(&format!("{}\0{kind}\0{}\0{}\n", e.rel.display(), e.len, e.modified));
    }
    Ok((entries, sha256_hex(lines.as_bytes())))
}

/// Copy the listed entries of `from` into the new folder `to`.
fn copy_tree(from: &Path, to: &Path, entries: &[Entry]) -> Result<(), Fail> {
    let fail = |what: &Path, e: std::io::Error| could("copy_failed", format!("{}: {e}", what.display()));
    std::fs::create_dir_all(to).map_err(|e| fail(to, e))?;
    for e in entries {
        let target = to.join(&e.rel);
        match &e.kind {
            Kind::Dir => std::fs::create_dir_all(&target).map_err(|x| fail(&target, x))?,
            Kind::File => {
                std::fs::copy(from.join(&e.rel), &target).map_err(|x| fail(&target, x))?;
            }
            #[cfg(unix)]
            Kind::Link(dest) => std::os::unix::fs::symlink(dest, &target).map_err(|x| fail(&target, x))?,
            // A link needs a privilege on Windows: it's left out of the copy.
            #[cfg(not(unix))]
            Kind::Link(_) => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    // These run `make` and `sh`.
    #[cfg(unix)]
    mod with_make {
        use super::super::*;

        /// A project the Make toolchain tests with `make test`: `lib.sh` has a function and a comment,
        /// `test.sh` checks the function's result.
        fn project(test_sh: &str) -> tempfile::TempDir {
            let d = tempfile::tempdir().unwrap();
            let w = |name: &str, text: &str| std::fs::write(d.path().join(name), text).unwrap();
            w("Makefile", "all:\n\t@sh -n lib.sh\ntest:\n\t@sh test.sh\n");
            w("lib.sh", "# a note nothing reads\nadd() { echo $(( $1 + $2 )); }\n");
            w("test.sh", test_sh);
            d
        }

        const GUARD: &str = ". ./lib.sh\n[ \"$(add 2 3)\" = 5 ] || { echo 'add is wrong' >&2; exit 1; }\necho scratch > scratch.txt\n";

        fn control(app: &Path, file: &str, find: &str, replace: &str, secs: Option<u64>) -> Value {
            let p = NegativeControlParams { file: file.into(), find: find.into(), replace: replace.into(), timeout_secs: secs };
            negative_control(app, &p, &CancelToken::default()).unwrap()
        }

        /// Breaking the guarded function is caught, and the project and its test's own writes stay
        /// out of the live tree.
        #[test]
        fn breaking_a_guarded_function_is_caught_and_the_project_is_untouched() {
            let d = project(GUARD);
            let r = control(d.path(), "lib.sh", "$1 + $2", "$1 - $2", None);
            assert_eq!((r["verdict"].as_str(), r["covered"].as_bool()), (Some("caught"), Some(true)), "{r}");
            assert_eq!(r["live_tree_unchanged"], json!(true));
            assert!(std::fs::read_to_string(d.path().join("lib.sh")).unwrap().contains("$1 + $2"));
            assert!(!d.path().join("scratch.txt").exists(), "the tests ran in the copy");
        }

        /// Changing text nothing depends on leaves the tests passing: reported as no teeth, not
        /// as covered.
        #[test]
        fn changing_dead_text_is_not_caught() {
            let d = project(GUARD);
            let r = control(d.path(), "lib.sh", "a note nothing reads", "another note", None);
            assert_eq!((r["verdict"].as_str(), r["covered"].as_bool()), (Some("not_caught"), Some(false)), "{r}");
        }

        /// A mutation that changed nothing, or aimed outside the project, isn't a verdict.
        #[test]
        fn a_mutation_that_changes_nothing_could_not_run() {
            let d = project(GUARD);
            let reason = |file, find: &str, replace: &str| control(d.path(), file, find, replace, None)["reason"].clone();
            assert_eq!(reason("lib.sh", "text that is not there", "x"), json!("mutation_no_effect"));
            assert_eq!(reason("lib.sh", "echo", "echo"), json!("mutation_no_effect"));
            assert_eq!(reason("lib.sh", "a", "b"), json!("mutation_no_effect"), "text that appears more than once");
            assert_eq!(reason("../lib.sh", "echo", "print"), json!("bad_file"));
            assert_eq!(reason("missing.sh", "echo", "print"), json!("bad_file"));
        }

        /// Tests already failing prove nothing when they fail again, so no verdict is given.
        #[test]
        fn a_failing_baseline_could_not_run() {
            let d = project("exit 1\n");
            let r = control(d.path(), "lib.sh", "$1 + $2", "$1 - $2", None);
            assert_eq!((r["verdict"].as_str(), r["reason"].as_str()), (Some("could_not_run"), Some("baseline_failed")), "{r}");
            assert!(r.get("mutated").is_none(), "the mutated run never happened: {r}");
        }

        /// A project with no test command to run is never reported as covered.
        #[test]
        fn a_project_with_no_tests_could_not_run() {
            let d = project(GUARD);
            std::fs::write(d.path().join("Makefile"), "all:\n\t@true\n").unwrap();
            std::fs::remove_file(d.path().join("test.sh")).unwrap();
            let r = control(d.path(), "lib.sh", "$1 + $2", "$1 - $2", None);
            assert_eq!((r["verdict"].as_str(), r["covered"].as_bool(), r["reason"].as_str()), (Some("could_not_run"), Some(false), Some("no_tests")), "{r}");
        }

        /// A mutant that doesn't build fails the tests for the wrong reason, so it isn't a catch.
        #[test]
        fn a_mutation_that_breaks_the_build_is_not_a_catch() {
            let d = project(GUARD);
            let r = control(d.path(), "lib.sh", "add() {", "add( {", None);
            assert_eq!((r["verdict"].as_str(), r["reason"].as_str()), (Some("could_not_run"), Some("mutation_breaks_build")), "{r}");
        }

        /// A run past its limit is stopped and reported, not waited out.
        #[test]
        fn a_run_past_its_limit_could_not_run() {
            let d = project("sleep 60\n");
            let r = control(d.path(), "lib.sh", "$1 + $2", "$1 - $2", Some(1));
            assert_eq!((r["verdict"].as_str(), r["reason"].as_str()), (Some("could_not_run"), Some("timed_out")), "{r}");
        }

        /// Tests that write into the live project are caught by the fingerprint, and the verdict is
        /// withdrawn.
        #[test]
        fn a_project_that_changes_during_the_control_is_never_covered() {
            let d = project("");
            let live = d.path().display();
            std::fs::write(d.path().join("test.sh"), format!("{GUARD}echo oops > '{live}/stray.txt'\n")).unwrap();
            let r = control(d.path(), "lib.sh", "$1 + $2", "$1 - $2", None);
            assert_eq!(
                (r["verdict"].as_str(), r["covered"].as_bool(), r["reason"].as_str()),
                (Some("could_not_run"), Some(false), Some("live_tree_changed")),
                "{r}"
            );
            assert_eq!(r["live_tree_unchanged"], json!(false));
        }
    }
}
