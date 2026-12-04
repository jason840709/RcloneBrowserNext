//! SMB spelling filters exercised through real rclone on the supported Unix platforms.
// Windows cannot create these source names and intentionally retains its existing name policy.
#![cfg(any(target_os = "macos", target_os = "linux"))]
use rbn_core::{local, models::TransferRequest};
use serde_json::json;
use std::{collections::BTreeMap, fs, path::PathBuf, process::Command};
fn exercise(pattern: &str, original: &str, stored: &str, include: bool, delete_excluded: bool) {
    exercise_direction(pattern, original, stored, include, delete_excluded, false, true);
}
fn exercise_direction(pattern: &str, original: &str, stored: &str, include: bool, delete_excluded: bool, reverse: bool, matches: bool) {
    let base=PathBuf::from(std::env::var_os("RBN_TEST_ROOT").expect("RBN_TEST_ROOT"))
        .join(format!("smb-filter-{}",uuid::Uuid::new_v4()));
    let source=base.join("source");let destination=base.join("destination");
    fs::create_dir_all(&source).unwrap();fs::create_dir_all(&destination).unwrap();
    fs::write(source.join(if reverse {stored} else {original}),"protected data").unwrap();
    fs::write(destination.join(if reverse {original} else {stored}),"protected data").unwrap();
    fs::write(source.join("keep.txt"),"keep").unwrap();fs::write(destination.join("keep.txt"),"keep").unwrap();
    let options=if include {json!({"include":[pattern]})} else {json!({"exclude":[pattern]})};
    let endpoints=if reverse {json!({"source":{"remote":"nas","path":"share/source"},"destination":{"remote":null,"path":destination}})} else {json!({"source":{"remote":null,"path":source},"destination":{"remote":"nas","path":"share/destination"}})};
    let req=TransferRequest::parse(&json!({"source":endpoints["source"],"destination":endpoints["destination"],"mode":"sync","dryRun":false,"selection":[],"options":options})).unwrap();
    let types=BTreeMap::from([("nas".to_owned(),"smb".to_owned())]);
    let filters=local::smb_filter_rules(rbn_core::models::option_filter_rules(&req.options),&req,&types);
    for pass in 1..=2 {
        let mut cmd=Command::new(std::env::var_os("RBN_TEST_RCLONE").expect("RBN_TEST_RCLONE"));
        cmd.args(["sync","--config=/dev/null","--retries=1","--size-only","--local-encoding=Slash,Ctl,Del,Dot","--use-json-log","-v"]);
        for rule in local::name_transform_rules(if reverse {local::SmbNames::FromServer} else {local::SmbNames::ToServer}) {cmd.arg(format!("--name-transform={rule}"));}
        for rule in &filters {cmd.arg(format!("--filter={rule}"));}
        if delete_excluded {cmd.arg("--delete-excluded");}
        let out=cmd.arg("--").arg(&source).arg(&destination).output().unwrap();
        let log=String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(),"{pattern}: {log}");
        assert_eq!(destination.join(if reverse {original} else {stored}).is_file(),!delete_excluded || matches == include,"{pattern}, pass {pass}: {log}");
        if destination.join(if reverse {original} else {stored}).is_file(){assert_eq!(fs::read_to_string(destination.join(if reverse {original} else {stored})).unwrap(),"protected data");}
        assert!(destination.join("keep.txt").exists() || (include && delete_excluded));
        if pass==2 {assert!(!log.contains("Copied (") && !log.contains("\"msg\":\"Deleted\""),"repeat changed: {pattern}: {log}");}
    }
    fs::remove_dir_all(base).unwrap();
}
#[test]
fn character_class_exclusions_preserve_existing_destination_until_delete_excluded() {
    for (pattern,plain,stored) in [("q[?].txt","q?.txt","q\u{f025}.txt"),("star[*].txt","star*.txt","star\u{f021}.txt"),("dot[.]","dot.","dot\u{f029}"),("q[?a].txt","q?.txt","q\u{f025}.txt"),("q[%-?].txt","q?.txt","q\u{f025}.txt")] {
        exercise(pattern,plain,stored,false,false);
        exercise(pattern,plain,stored,false,true);
    }
}
#[test]
fn character_class_includes_reach_stable_sync_without_deleting_other_files() {
    for (pattern,plain,stored) in [("q[?].txt","q?.txt","q\u{f025}.txt"),("star[*].txt","star*.txt","star\u{f021}.txt"),("dot[.]","dot.","dot\u{f029}"),("q[?a].txt","q?.txt","q\u{f025}.txt"),("q[%-?].txt","q?.txt","q\u{f025}.txt")] {
        exercise(pattern,plain,stored,true,false);
    }
}

#[test]
fn negated_classes_have_identical_membership_on_both_sides() {
    for include in [false,true] { for delete in [false,true] {
        exercise_direction("q[^?].txt","q?.txt","q\u{f025}.txt",include,delete,false,false);
    }}
}
#[test]
fn reverse_character_classes_protect_destination_and_reach_stable_sync() {
    for include in [false,true] { for delete in [false,true] {
        exercise_direction("q[\u{f025}].txt","q?.txt","q\u{f025}.txt",include,delete,true,true);
        exercise_direction("dot[\u{f029}]","dot.","dot\u{f029}",include,delete,true,true);
    }}
}
