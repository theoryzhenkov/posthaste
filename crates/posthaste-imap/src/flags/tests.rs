use std::collections::BTreeSet;

use imap_client::imap_types::flag::Flag;
use posthaste_domain_model::{Keyword, SystemKeyword};

use super::*;

fn flags(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| value.to_string()).collect()
}

#[test]
fn imap_system_flags_map_to_system_keywords() {
    let keywords = imap_flag_keywords(&flags(&[
        "\\Seen",
        "\\Flagged",
        "\\Answered",
        "\\Draft",
        IMAP_FLAG_FORWARDED,
    ]));

    assert_eq!(
        keywords,
        BTreeSet::from([
            Keyword::System(SystemKeyword::Seen),
            Keyword::System(SystemKeyword::Flagged),
            Keyword::System(SystemKeyword::Answered),
            Keyword::System(SystemKeyword::Draft),
            Keyword::System(SystemKeyword::Forwarded),
        ])
    );
}

#[test]
fn imap_system_flags_match_case_insensitively() {
    let keywords = imap_flag_keywords(&flags(&["\\SEEN", "\\flagged", "\\FORWARDED"]));

    assert_eq!(
        keywords,
        BTreeSet::from([Keyword::SEEN, Keyword::FLAGGED, Keyword::FORWARDED])
    );
}

#[test]
fn custom_imap_flags_map_to_other_keywords() {
    let keywords = imap_flag_keywords(&flags(&["project-x", "$Junk", "$MDNSent"]));

    assert_eq!(
        keywords.iter().map(Keyword::as_str).collect::<Vec<_>>(),
        ["$junk", "$mdnsent", "project-x"]
    );
    assert!(keywords.iter().all(|k| matches!(k, Keyword::Other(_))));
}

#[test]
fn a_dollar_forwarded_keyword_flag_canonicalizes_to_the_system_keyword() {
    assert_eq!(
        imap_flag_keywords(&flags(&["$Forwarded"])),
        BTreeSet::from([Keyword::FORWARDED])
    );
}

#[test]
fn backslash_flags_that_are_not_keywords_are_ignored() {
    let keywords = imap_flag_keywords(&flags(&["\\Seen", "\\Deleted", "\\Recent", "\\Unknown"]));

    assert_eq!(keywords, BTreeSet::from([Keyword::SEEN]));
}

#[test]
fn duplicate_flags_collapse() {
    let keywords = imap_flag_keywords(&flags(&["\\Seen", "\\seen", "$seen"]));

    assert_eq!(keywords, BTreeSet::from([Keyword::SEEN]));
}

#[test]
fn a_flag_that_is_not_a_valid_keyword_is_dropped_not_fatal() {
    // Too long for RFC 8621 §4.1.1; the sibling flags still map.
    let too_long = "a".repeat(256);

    let keywords = imap_flag_keywords(&flags(&["\\Seen", &too_long, "project-x"]));

    assert_eq!(
        keywords,
        BTreeSet::from([Keyword::SEEN, Keyword::test("project-x")])
    );
    assert_eq!(
        keyword_for_imap_flag(&too_long),
        Err(InvalidKeyword::TooLong)
    );
}

#[test]
fn keywords_map_to_imap_system_flags_and_back() {
    let keywords = BTreeSet::from([
        Keyword::SEEN,
        Keyword::FLAGGED,
        Keyword::ANSWERED,
        Keyword::DRAFT,
        Keyword::FORWARDED,
    ]);

    let flags = imap_flags_for_keywords(&keywords).expect("flags");

    // BTreeSet order is canonical string order.
    assert_eq!(
        flags,
        vec![
            Flag::Answered,
            Flag::Draft,
            Flag::Flagged,
            Flag::try_from("$Forwarded").expect("forwarded keyword flag"),
            Flag::Seen,
        ]
    );
    let round_trip = flags
        .iter()
        .map(|flag| flag.to_string())
        .collect::<Vec<_>>();
    assert_eq!(imap_flag_keywords(&round_trip), keywords);
}

#[test]
fn other_keywords_map_to_imap_keyword_flags() {
    let keywords = BTreeSet::from([Keyword::test("project-x"), Keyword::test("$junk")]);

    let flags = imap_flags_for_keywords(&keywords).expect("custom keyword flags");

    assert_eq!(
        flags,
        vec![
            Flag::try_from("$junk").expect("custom keyword"),
            Flag::try_from("project-x").expect("custom keyword"),
        ]
    );
    let round_trip = flags
        .iter()
        .map(|flag| flag.to_string())
        .collect::<Vec<_>>();
    assert_eq!(imap_flag_keywords(&round_trip), keywords);
}
