use super::*;
use crate::claude_usage::grants::resets;

fn read(body: &str) -> Result<Resets, Failure> {
    match resets(body.as_bytes(), NOW)? {
        Found::Resets(resets) => Ok(resets),
        Found::NotEligible { .. } => panic!("not eligible"),
    }
}

#[test]
fn the_usable_resets_of_live_grants_are_counted_with_the_first_end() {
    let body = answer(&program(&[
        grant("g1", 2, Some(LATER)),
        grant("g2", 1, Some(ENDS)),
        grant("g3", 1, None),
    ]));
    assert_eq!(
        read(&body),
        Ok(Resets {
            available: 4,
            next_expires_at_ms: Some(ENDS_MS),
            observed_at_ms: NOW
        })
    );
}

#[test]
fn paused_ended_unusable_and_empty_grants_are_left_out() {
    let ended = "2026-01-01T00:00:00Z";
    let grants = [
        grant("g1", 1, Some(LATER)),
        grant("g2", 3, Some(ended)),
        grant("g3", 3, Some(ENDS)).replace(r#""paused":false"#, r#""paused":true"#),
        grant("g4", 3, Some(ENDS)).replace(r#""usable_now":true"#, r#""usable_now":false"#),
        grant("g9", 0, Some(ENDS)),
    ];
    let resets = read(&answer(&program(&grants))).unwrap();
    assert_eq!(
        (resets.available, resets.next_expires_at_ms),
        (1, Some(1_769_904_000_000))
    );
}

/// A count is given only for an answer that states eligibility and its
/// grants in full: anything less is unknown, never a number.
#[test]
fn an_incomplete_answer_or_grant_gives_no_count() {
    let whole = grant("g1", 3, Some(ENDS));
    let parts = [
        (r#""id":"g1","#, ""),
        (r#""id":"g1""#, r#""id":"G 1""#),
        (r#""id":"g1""#, r#""id":"""#),
        (r#""id":"g1""#, r#""id":7"#),
        (r#""usable_now":true,"#, ""),
        (r#""paused":false,"#, ""),
        (r#""paused":false"#, r#""paused":"no""#),
        (r#""ends_at":"2026-01-12T10:00:00Z","#, ""),
        (r#""2026-01-12T10:00:00Z""#, r#""soon""#),
        (r#""resets_left":3"#, r#""resets_left":"3""#),
        (r#""resets_left":3"#, r#""resets_left":3.5"#),
        (r#""resets_left":3,"#, ""),
    ];
    let incomplete = [
        // The programme without its eligibility or its grants.
        answer("{}"),
        answer(r#"{"eligible":"yes","grants":[]}"#),
        answer(r#"{"eligible":true}"#),
        answer(r#"{"eligible":true,"grants":null}"#),
        answer(r#"{"eligible":true,"grants":{}}"#),
        // A grant with only a count and that it can be used now.
        answer(&program(&[r#"{"resets_left":4,"usable_now":true}"#.into()])),
        answer(&program(&[whole.clone(), r#"["g8",3]"#.into()])),
    ]
    .into_iter()
    .chain(parts.map(|(from, to)| {
        assert!(whole.contains(from), "{from}");
        answer(&program(&[
            grant("g0", 1, None),
            whole.replacen(from, to, 1),
        ]))
    }));
    for body in incomplete {
        assert_eq!(read(&body), Err(Failure::Answer), "{body}");
    }
}

/// An account outside the programme is said to be, as Claude's usage
/// service gave it on 2026-11-23; an answer that says nothing of the
/// programme leaves the resets unknown. Neither is zero resets.
#[test]
fn an_account_outside_the_programme_is_not_eligible_and_silence_is_unknown() {
    let outside = r#"{"at_limit":false,"cooldown_until":null,"eligible":false,"event_props":null,"exhausted":[],"grants":[],"ineligible_reason":"invented","next_grant_id":null,"weekly_resets_at":null}"#;
    assert_eq!(
        resets(answer(outside).as_bytes(), NOW),
        Ok(Found::NotEligible {
            observed_at_ms: NOW
        })
    );
    for silent in [
        r#"{"five_hour":{"utilization":1}}"#.to_owned(),
        answer("null"),
        answer(r#"["g1"]"#),
        // The service could not tell, which Claude Code 2.1.330 takes
        // as no answer.
        answer(r#"{"eligible":false,"ineligible_reason":"unavailable","grants":[]}"#),
    ] {
        assert_eq!(read(&silent), Err(Failure::NoWindows), "{silent}");
    }
    assert_eq!(read("[]"), Err(Failure::Answer));
    assert_eq!(read("<html>"), Err(Failure::Answer));
}
