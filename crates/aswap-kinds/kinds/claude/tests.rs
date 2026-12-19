use super::*;

#[test]
fn the_manifest_names_this_modules_implementations() {
    let kind = kind();
    let m = kind.manifest();
    assert_eq!(m.kind.id.as_str(), "claude");
    assert_eq!(m.credentials.access_only, creds::ID);
    assert_eq!(m.usage.parser, screen::ID);
    assert_eq!(m.run.limit_screen, limit::ID);
    assert!(m.run.refuse_args.is_empty());
    assert_eq!(m.run.early_notice_s, None);
}
