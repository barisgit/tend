//! `tend browse`, `tend remove` and `tend removed` on real files, repositories and backups.

mod browse;
mod checks;
mod git;
mod held;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use serde_json::Value;

use crate::fixture::{Sandbox, describe, write};

/// A sandbox whose home folder is its `home`, holding `code`, the only root of set `code`.
fn sandbox() -> Sandbox {
    let sandbox = Sandbox::new();
    fs::create_dir_all(sandbox.path("home/code")).unwrap();
    sandbox.config(&set(&sandbox, ""));
    sandbox
}

fn set(sandbox: &Sandbox, more: &str) -> String {
    let root = sandbox.path("home/code");
    format!(
        "backup_set(name = \"code\", roots = [\"{}\"], to = [dest])\n{more}",
        root.display()
    )
}

fn tend(sandbox: &Sandbox, args: &[&str]) -> Output {
    let mut command = sandbox.command(args);
    command.env("HOME", sandbox.path("home"));
    command.env("GIT_CONFIG_GLOBAL", "/dev/null");
    command.output().unwrap()
}

/// The envelope of `tend <args> --json`.
fn json(sandbox: &Sandbox, args: &[&str]) -> Value {
    let output = tend(sandbox, &[args, &["--json"]].concat());
    serde_json::from_slice(&output.stdout).unwrap_or_else(|e| panic!("{e}: {}", describe(&output)))
}

/// Backs up set `code`, so that nothing in it is newer than its last complete backup.
fn back_up(sandbox: &Sandbox) {
    if !sandbox.path("repo").exists() {
        sandbox.init_repo("repo");
    }
    let output = tend(sandbox, &["backup"]);
    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
}

fn text(path: &Path) -> &str {
    path.to_str().unwrap()
}

/// What a dry run says about `path`.
fn check(sandbox: &Sandbox, path: &Path) -> Value {
    let report = json(sandbox, &["remove", text(path), "--dry-run"]);
    assert_eq!(report["ok"], true, "{report:#}");
    report["data"]["items"][0].clone()
}

/// The codes of the facts of `level`, in order.
fn codes<'a>(check: &'a Value, level: &str) -> Vec<&'a str> {
    let facts = check["facts"].as_array().unwrap().iter();
    let of_level = facts.filter(|fact| fact["level"] == level);
    of_level
        .map(|fact| fact["code"].as_str().unwrap())
        .collect()
}

/// The text of the first fact with this code.
fn fact<'a>(check: &'a Value, code: &str) -> &'a str {
    let mut facts = check["facts"].as_array().unwrap().iter();
    let found = facts.find(|fact| fact["code"] == code);
    found.unwrap_or_else(|| panic!("no {code} in {check:#}"))["text"]
        .as_str()
        .unwrap()
}

fn token(check: &Value) -> &str {
    let token = check["token"].as_str();
    token.unwrap_or_else(|| panic!("no token: {check:#}"))
}

/// Removes `path` with the token of an earlier `check` and returns its item.
fn act(sandbox: &Sandbox, path: &Path, check: &Value) -> Value {
    let args = ["remove", text(path), "--accept", "--token", token(check)];
    let report = json(sandbox, &args);
    let item = report["data"]["items"][0].clone();
    assert_eq!(report["ok"], item["status"] == "held", "{report:#}");
    item
}

/// Checks and removes `path`; returns its id.
fn hold(sandbox: &Sandbox, path: &Path) -> String {
    let item = act(sandbox, path, &check(sandbox, path));
    assert_eq!(item["status"], "held", "{item:#}");
    item["id"].as_str().unwrap().to_owned()
}

/// Every file and directory under `dir`, relative to it, with the contents of files.
fn contents(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut found = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        for entry in fs::read_dir(&next).unwrap() {
            let path = entry.unwrap().path();
            let relative = path.strip_prefix(dir).unwrap().to_path_buf();
            if path.symlink_metadata().unwrap().is_dir() {
                found.push((relative, Vec::new()));
                stack.push(path);
            } else {
                found.push((relative, fs::read(&path).unwrap_or_default()));
            }
        }
    }
    found.sort();
    found
}

/// A folder of two files outside every backup set.
fn films(sandbox: &Sandbox) -> PathBuf {
    let films = sandbox.path("home/films");
    write(&films.join("a.mov"), "a film");
    write(&films.join("more/b.mov"), "another");
    films
}
