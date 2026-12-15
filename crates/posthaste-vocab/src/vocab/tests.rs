use std::collections::BTreeSet;

use super::*;

#[test]
fn mailbox_roles_preserve_serialized_strings() {
    let values = MailboxRole::ALL
        .into_iter()
        .map(MailboxRole::as_str)
        .collect::<Vec<_>>();

    assert_eq!(
        values,
        ["inbox", "archive", "drafts", "sent", "junk", "trash", "snooze"]
    );
    assert_eq!(MailboxRole::parse("sent"), Some(MailboxRole::Sent));
    assert_eq!(MailboxRole::parse("snooze"), Some(MailboxRole::Snooze));
    assert_eq!(MailboxRole::parse("Sent"), None);
    assert_eq!(MailboxRole::parse("all"), None);
    assert_eq!(
        serde_json::to_string(&MailboxRole::Inbox).expect("serialize role"),
        "\"inbox\""
    );
    assert_eq!(
        serde_json::from_str::<MailboxRole>("\"trash\"").expect("deserialize role"),
        MailboxRole::Trash
    );
    assert_eq!(
        serde_json::from_str::<MailboxRole>("\"snooze\"").expect("deserialize role"),
        MailboxRole::Snooze
    );
}

#[test]
fn system_keywords_preserve_serialized_strings() {
    let values = SystemKeyword::ALL
        .into_iter()
        .map(SystemKeyword::as_str)
        .collect::<Vec<_>>();

    assert_eq!(
        values,
        ["$seen", "$draft", "$flagged", "$answered", "$forwarded"]
    );
    assert_eq!(
        SystemKeyword::parse("$flagged"),
        Some(SystemKeyword::Flagged)
    );
    assert_eq!(SystemKeyword::parse("flagged"), None);
    assert_eq!(
        serde_json::to_string(&SystemKeyword::Seen).expect("serialize keyword"),
        "\"$seen\""
    );
    assert_eq!(
        serde_json::from_str::<SystemKeyword>("\"$draft\"").expect("deserialize keyword"),
        SystemKeyword::Draft
    );
}

fn other(value: &str) -> Keyword {
    match Keyword::new(value).expect("valid keyword") {
        keyword @ Keyword::Other(_) => keyword,
        Keyword::System(system) => panic!("{system:?} is a system keyword"),
    }
}

#[test]
fn system_keywords_canonicalize_to_the_system_variant() {
    for spelling in ["$seen", "$Seen", "$SEEN"] {
        assert_eq!(
            Keyword::new(spelling),
            Ok(Keyword::System(SystemKeyword::Seen))
        );
    }
    for system in SystemKeyword::ALL {
        assert_eq!(Keyword::new(system.as_str()), Ok(Keyword::System(system)));
        assert_eq!(Keyword::System(system).as_str(), system.as_str());
    }
    assert_eq!(Keyword::SEEN, Keyword::test("$SEEN"));
    assert_eq!("$Flagged".parse::<Keyword>(), Ok(Keyword::FLAGGED));
}

#[test]
fn other_keywords_cannot_hold_a_system_keyword() {
    // OtherKeyword's field is private, so `Keyword::new` is the only way in
    // and it must never produce `Other` for a system name, whatever the case.
    for system in SystemKeyword::ALL {
        let upper = system.as_str().to_ascii_uppercase();
        assert!(matches!(Keyword::new(&upper), Ok(Keyword::System(_))));
    }
    // Near misses stay Other.
    assert!(matches!(Keyword::new("seen"), Ok(Keyword::Other(_))));
    assert!(matches!(Keyword::new("$seen2"), Ok(Keyword::Other(_))));
}

#[test]
fn keywords_differing_only_in_case_are_equal_and_hash_alike() {
    use std::collections::{BTreeSet, HashSet};

    let a = Keyword::test("$Junk");
    let b = Keyword::test("$JUNK");

    assert_eq!(a, b);
    assert_eq!(a.as_str(), "$junk");
    assert_eq!(HashSet::from([a.clone(), b.clone()]).len(), 1);
    assert_eq!(BTreeSet::from([a, b]).len(), 1);
}

#[test]
fn ordering_is_canonical_string_order() {
    let mut keywords = [
        Keyword::SEEN,
        Keyword::test("$junk"),
        Keyword::FLAGGED,
        Keyword::test("work"),
        Keyword::ANSWERED,
    ];
    keywords.sort();

    let strings = keywords.iter().map(Keyword::as_str).collect::<Vec<_>>();
    let mut sorted = strings.clone();
    sorted.sort();
    assert_eq!(strings, sorted);
    assert_eq!(strings, ["$answered", "$flagged", "$junk", "$seen", "work"]);
}

#[test]
fn unknown_dollar_keywords_round_trip_unchanged() {
    for value in ["$junk", "$notjunk", "$mdnsent", "$phishing", "project-x"] {
        let keyword = other(value);

        assert_eq!(keyword.as_str(), value);
        assert_eq!(keyword.to_string(), value);
        assert_eq!(String::from(keyword.clone()), value);
        let json = serde_json::to_string(&keyword).expect("serialize");
        assert_eq!(json, format!("\"{value}\""));
        assert_eq!(
            serde_json::from_str::<Keyword>(&json).expect("parse"),
            keyword
        );
    }
}

#[test]
fn every_forbidden_character_is_rejected() {
    for bad in ['(', ')', '{', ']', '%', '*', '"', '\\'] {
        assert_eq!(
            Keyword::new(format!("a{bad}b")),
            Err(InvalidKeyword::ForbiddenChar(bad)),
            "{bad:?}"
        );
    }
}

#[test]
fn characters_outside_the_printable_ascii_range_are_rejected() {
    for bad in [
        ' ',
        '\t',
        '\n',
        '\0',
        '\x1f',
        '\x7f',
        'é',
        '日',
        '\u{1F600}',
    ] {
        assert_eq!(
            Keyword::new(format!("a{bad}b")),
            Err(InvalidKeyword::ForbiddenChar(bad)),
            "{bad:?}"
        );
    }
}

#[test]
fn the_printable_range_edges_are_accepted() {
    // %x21 `!` and %x7E `~` are the inclusive bounds; `[` is not excluded.
    assert!(Keyword::new("!").is_ok());
    assert!(Keyword::new("~").is_ok());
    assert!(Keyword::new("[tag").is_ok());
}

#[test]
fn length_bounds_are_one_to_two_hundred_fifty_five() {
    assert_eq!(Keyword::new(""), Err(InvalidKeyword::Empty));
    assert!(Keyword::new("a").is_ok());
    assert!(Keyword::new("a".repeat(255)).is_ok());
    assert_eq!(Keyword::new("a".repeat(256)), Err(InvalidKeyword::TooLong));
}

#[test]
fn serde_rejects_invalid_keywords() {
    for json in ["\"\"", "\"has space\"", "\"a(b\"", "\"é\""] {
        assert!(serde_json::from_str::<Keyword>(json).is_err(), "{json}");
    }
    assert!(serde_json::from_str::<BTreeSet<Keyword>>("[\"$seen\", \"a b\"]").is_err());
    assert_eq!(
        serde_json::from_str::<Keyword>("\"$Seen\"").expect("parse"),
        Keyword::SEEN
    );
}

#[test]
fn a_keyword_set_serializes_as_a_sorted_json_array() {
    let set = BTreeSet::from([Keyword::SEEN, Keyword::test("$junk"), Keyword::ANSWERED]);

    assert_eq!(
        serde_json::to_string(&set).expect("serialize"),
        "[\"$answered\",\"$junk\",\"$seen\"]"
    );
}

#[test]
fn only_snooze_is_not_a_provider_role() {
    for role in MailboxRole::ALL {
        assert_eq!(
            role.is_provider_role(),
            role != MailboxRole::Snooze,
            "{role:?}"
        );
    }
}
