// Puts the patches of Ferrofluid on top of Magnetite and saves them again.

use anyhow::{Context, Result, bail, ensure};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const HELP: &str = "\
cargo tool setup            Makes server from the linked Magnetite and the patches
cargo tool save             Writes the commits in server back to patches
cargo tool update <commit>  Moves the link and the patches to another commit of Magnetite";
// Marks the commit of Magnetite below the patches.
const BASE: &str = "upstream-base";
const BRANCH: &str = "ferrofluid";
// Takes the place of the address git would push to.
const NO_PUSH: &str = "pushing-to-magnetite-is-off";

fn root() -> PathBuf {
    let tool = Path::new(env!("CARGO_MANIFEST_DIR"));
    tool.parent().unwrap_or(tool).to_path_buf()
}

fn server() -> PathBuf {
    root().join("server")
}

// The submodule that links to the code of Magnetite.
fn magnetite() -> PathBuf {
    root().join("magnetite")
}

// Runs git in a folder and shows what it says.
fn git<S: AsRef<OsStr>>(dir: &Path, args: &[S]) -> Result<()> {
    let status = Command::new("git").current_dir(dir).args(args).status()?;
    ensure!(status.success(), "git failed in {}", dir.display());
    Ok(())
}

// Runs git in a folder and gives what it prints.
fn ask(dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git").current_dir(dir).args(args).output()?;
    let error = String::from_utf8_lossy(&out.stderr);
    ensure!(out.status.success(), "git {}: {}", args[0], error.trim());
    Ok(String::from_utf8(out.stdout)?.trim().to_owned())
}

// The patches in the order they apply.
fn patches() -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(root().join("patches"))? {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == "patch") {
            out.push(path);
        }
    }
    out.sort();
    Ok(out)
}

// Stops before work in server that no patch holds yet is lost.
fn check_clean() -> Result<()> {
    let dir = server();
    let open = ask(&dir, &["status", "--porcelain"])?;
    ensure!(
        open.is_empty(),
        "server has changes without a commit\n{open}"
    );
    Ok(())
}

fn setup() -> Result<()> {
    let (dir, link) = (server(), magnetite());
    if dir.exists() {
        bail!("server exists already. Save its commits and delete it to start over");
    }
    git(&root(), &["submodule", "update", "--init", "magnetite"])?;
    let base = ask(&link, &["rev-parse", "HEAD"])?;
    let clone = [
        "clone",
        "-q",
        "--no-checkout",
        "--config",
        "core.autocrlf=false",
    ];
    let mut args: Vec<_> = clone.iter().map(|a| a.into()).collect();
    args.extend([link.clone().into_os_string(), dir.clone().into_os_string()]);
    git(&root(), &args)?;
    // Nothing of Ferrofluid may reach the repository of Magnetite.
    for repository in [&link, &dir] {
        git(
            repository,
            &["remote", "set-url", "--push", "origin", NO_PUSH],
        )?;
    }
    git(&dir, &["checkout", "-q", "-B", BRANCH, &base])?;
    git(&dir, &["tag", "-f", BASE, &base])?;
    apply(&dir)
}

fn apply(dir: &Path) -> Result<()> {
    let patches = patches()?;
    if !patches.is_empty() {
        let mut args = vec!["am".into(), "--3way".into(), "--keep-cr".into()];
        args.extend(patches.iter().map(|p| p.clone().into_os_string()));
        git(dir, &args)?;
    }
    println!("server holds Magnetite with {} patches", patches.len());
    Ok(())
}

fn save() -> Result<()> {
    check_clean()?;
    let new = root().join("patches.new");
    if new.exists() {
        fs::remove_dir_all(&new)?;
    }
    let out = new.to_string_lossy();
    let range = format!("{BASE}..HEAD");
    let args = [
        "format-patch",
        "-q",
        "-N",
        "--zero-commit",
        "--no-signature",
    ];
    let more = ["--full-index", "--no-stat", "-o", &out, &range];
    git(&server(), &[&args[..], &more[..]].concat())?;
    // The old patches go only once the new ones are written.
    for old in patches()? {
        fs::remove_file(old)?;
    }
    let mut count = 0;
    for entry in fs::read_dir(&new).into_iter().flatten() {
        let entry = entry?;
        fs::rename(entry.path(), root().join("patches").join(entry.file_name()))?;
        count += 1;
    }
    let _ = fs::remove_dir(&new);
    println!("saved {count} patches");
    Ok(())
}

fn update(commit: &str) -> Result<()> {
    check_clean()?;
    let (dir, link) = (server(), magnetite());
    git(&link, &["fetch", "-q", "origin", commit])?;
    git(&link, &["checkout", "-q", "--detach", "FETCH_HEAD"])?;
    git(&dir, &["fetch", "-q", &link.to_string_lossy(), "HEAD"])?;
    let new = ask(&dir, &["rev-parse", "FETCH_HEAD"])?;
    let old = ask(&dir, &["rev-parse", BASE])?;
    git(&dir, &["tag", "-f", BASE, &new])?;
    git(&dir, &["rebase", "--onto", &new, &old, BRANCH])
        .context("fix the conflict in server, run git rebase --continue, then cargo tool save")?;
    save()
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args[..] {
        ["setup"] => setup(),
        ["save"] => save(),
        ["update", commit] => update(commit),
        _ => {
            println!("{HELP}");
            Ok(())
        }
    }
}
