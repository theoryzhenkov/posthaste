//! Every (state × event) pair over a representative value of each: exactly
//! the pairs the L2-authored-mail §3 table lists are accepted, with the
//! table's result; every other pair is refused and changes nothing.

mod common;

use common::*;

#[test]
fn only_the_table_accepts_and_everything_else_changes_nothing() {
    let rows = table();
    let (states, events) = (states(), events());
    let mut accepted = 0;
    for state in &states {
        for ev in &events {
            let listed: Vec<&Row> = rows
                .iter()
                .filter(|r| &r.state == state && &r.ev == ev)
                .collect();
            assert!(
                listed.len() <= 1,
                "{state:?} / {ev:?} is in the table twice"
            );
            match (drive(state, ev), listed.first()) {
                (Ok(seen), Some(row)) => {
                    assert_row(row, &seen);
                    accepted += 1;
                }
                (Ok(seen), None) => {
                    panic!("{state:?} / {ev:?} accepted but not in the table: {seen:?}")
                }
                (Err(()), Some(row)) => panic!("{}: in the table but refused", row.name),
                (Err(()), None) => {}
            }
        }
    }
    assert_eq!(
        accepted,
        rows.len(),
        "a table row names a pair outside the enumeration"
    );
    assert_eq!(states.len() * events.len(), 7 * 16);
}
