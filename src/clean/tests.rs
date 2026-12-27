use std::fs::{self, File};
use std::time::Duration;

use super::*;
use crate::state::StateDir;

/// Config validation refuses delete mode for `children`; were it bypassed, the engine still
/// deletes nothing, not even an old child that carries a build tool's signature.
#[test]
fn the_engine_never_deletes_a_child_even_for_a_delete_mode_rule() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let home = fs::canonicalize(temp.path()).unwrap();
    let old = SystemTime::now() - Duration::from_hours(24 * 90);
    let backdate = |path: &Path| File::open(path).unwrap().set_modified(old).unwrap();
    let child = home.join("cache/package");
    fs::create_dir_all(&child).unwrap();
    let tag = child.join("CACHEDIR.TAG");
    fs::write(&tag, "Signature: 8a477f597d28d172789f06886806bc55\n").unwrap();
    let file = home.join("cache/package.tgz");
    fs::write(&file, "x").unwrap();
    for path in [&tag, &child, &file] {
        backdate(path);
    }
    let locations = Locations {
        config_file: home.join("config.star"),
        state_dir: home.join("state"),
        #[cfg(target_os = "macos")]
        log_file: home.join("log"),
        home: home.clone(),
    };
    let config = Config {
        machine: "test".to_owned(),
        destinations: Vec::new(),
        sets: Vec::new(),
        rules: vec![Rule {
            name: "cache".to_owned(),
            roots: vec![home.join("cache")],
            scan: Scan::Children,
            mode: Mode::Delete,
            evaluate: None,
        }],
        commands: Vec::new(),
        usage_roots: Vec::new(),
    };
    let state = StateDir::new(locations.state_dir.clone());
    let report = run(&config, &locations, &state, None, "manual", &mut || {}).unwrap();
    let verdicts: Vec<_> = report.plan.findings.iter().map(|f| &f.verdict).collect();
    assert_eq!(verdicts, [&Verdict::SuggestNoSignature; 2]);
    assert!(report.actions.is_empty());
    assert!(tag.exists() && file.exists());
}
