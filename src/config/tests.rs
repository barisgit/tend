use super::*;

fn load(option: &str) -> Result<Config, Vec<Diagnostic>> {
    let temp = tempfile::tempdir().expect("sandbox");
    let home = temp.path().to_owned();
    fs::create_dir(home.join("project")).expect("root");
    let locations = Locations {
        config_file: home.join("config.star"),
        state_dir: home.join("state"),
        #[cfg(target_os = "macos")]
        log_file: home.join("log"),
        home,
    };
    evaluate(
        &locations,
        format!(
            r#"load("std.star", "std_keep")
machine = "test"
d = destination(name="d", repo="repo", password=password_file("pw"))
backup_set(name="project", roots=["~/project"], to=[d]{option})
"#
        ),
    )
}

#[test]
fn archiving_requires_an_explicit_age_of_at_least_one_day() {
    for bad in ["0d", "23h", "86399s", "never"] {
        let errors = load(&format!(", archive_after=\"{bad}\"")).expect_err("unsafe age");
        assert!(
            errors
                .iter()
                .any(|e| e.code == Code::InvalidArchiveAfter && e.to_string().contains("24h")),
            "{errors:?}"
        );
    }
    for (option, seconds) in [
        ("", None),
        (", archive_after=\"24h\"", Some(86_400)),
        (", archive_after=\"60d\"", Some(5_184_000)),
    ] {
        let config = load(option).expect("valid age");
        assert_eq!(
            config.sets[0].archive_after,
            seconds.map(Duration::from_secs)
        );
    }
}

#[test]
fn keep_lines_are_opt_in_and_only_re_include() {
    assert_eq!(
        load("").expect("no keep").sets[0].keep,
        Vec::<String>::new()
    );
    let preset = load(", keep=std_keep").expect("preset");
    assert_eq!(preset.sets[0].keep, [".env", ".env.*"]);
    for bad in ["!.env", "", "# comment", " .env", ".env "] {
        let errors = load(&format!(", keep=[{bad:?}]")).expect_err("not a keep line");
        assert!(
            errors.iter().any(|e| e.code == Code::InvalidKeep),
            "{bad}: {errors:?}"
        );
    }
}
