//! No amount of the machine budget in what strangers read (#560): what a booking costs, what was spent and the limit
//! stay in mek's logs and its database. New answers are written without them; an answer stored by a mek before #560 has
//! them in its text, and it is shown again when it is reused or kept, so they are taken out here.

use mek_machines::ledger::AT_LIMIT;
use serde_json::Value;
use std::borrow::Cow;

/// What the check of a job says that was booked past a limit that only warns.
pub(crate) const PAST_LIMIT: &str =
    "The monthly limit for machines is reached. It only warns here, so this job got its machine all the same.";

/// The key of a job's cost in its stored value.
const CENTS: &str = "cents";

/// What an answer's value gives the pipeline: all of it but the job's cost, as a pipeline can put what it gets in a check.
pub(crate) fn for_program(value: &Value) -> Value {
    let mut value = value.clone();
    if let Some(fields) = value.as_object_mut() {
        fields.remove(CENTS);
    }
    value
}

/// A machine job's stored summary without the amounts that a mek before #560 wrote in it. Only mek's own sentences are
/// changed, above the `Time:` line: the job's log is below it.
pub(crate) fn stored(summary: &str) -> Cow<'_, str> {
    let (head, rest) = summary.split_at(summary.find("\n\nTime: ").unwrap_or(summary.len()));
    let refused = format!("no booking: {AT_LIMIT}");
    let old = [
        ("Booked past the budget: $", "\n\n", PAST_LIMIT),
        ("built once for every share (", " here)", "built once for every share"),
        ("no booking: $", " would pass the limit", refused.as_str()),
    ];
    let mut said = Cow::Borrowed(head);
    for (from, to, now) in old {
        let Some((before, after)) = said.split_once(from) else { continue };
        // Without its end the sentence was cut: what is left of it goes.
        let after = after.split_once(to).map_or("", |(_, after)| after);
        said = Cow::Owned(format!("{before}{now}{after}"));
    }
    match said {
        Cow::Borrowed(_) => Cow::Borrowed(summary),
        Cow::Owned(said) => Cow::Owned(said + rest),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_old_answers_amounts_are_taken_out_and_its_log_is_left() {
        let log = "```\nBooked past the budget: $1.00 is what this test prints\n```";
        let old = format!(
            "test ran\n\nThe archive of test binaries was built once for every share (70 ¢ of the 100 ¢ here): Time: 1.00 s in all.\n\n\
             Booked past the budget: $210.20 was spent or booked in 2026-12, past the limit of $200.00.\n\nTime: 2.00 s in all.\n\n{log}"
        );
        let new = format!(
            "test ran\n\nThe archive of test binaries was built once for every share: Time: 1.00 s in all.\n\n\
             {PAST_LIMIT}\n\nTime: 2.00 s in all.\n\n{log}"
        );
        assert_eq!(stored(&old), new);
        assert!(matches!(stored(&new), Cow::Borrowed(_)), "a new one is left as it is");
        let refused = "mek couldn't run `test()` on a machine: no booking: ";
        let old = format!("{refused}$24.90 of $25.00 is spent or booked this month; $0.22 more would pass the limit");
        assert_eq!(stored(&old), format!("{refused}{AT_LIMIT}"));
        assert_eq!(stored(&old[..old.len() - 9]), format!("{refused}{AT_LIMIT}"), "cut in the middle");
    }
}
