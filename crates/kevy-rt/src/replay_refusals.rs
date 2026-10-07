//! Records a replay handed to the command layer that it refused: a
//! command this release does not know (a log a newer release wrote), or
//! one it answered with an error. Counted and named once the replay ends,
//! so neither passes for a clean replay.

use kevy_resp::ArgvView;

#[derive(Debug, Default)]
pub(crate) struct ReplayRefusals {
    unknown: u64,
    failed: u64,
    first_unknown: Option<String>,
    first_failed: Option<(String, String)>,
}

impl ReplayRefusals {
    /// Look at the reply `args` got.
    #[inline]
    pub(crate) fn note<A: ArgvView + ?Sized>(&mut self, args: &A, reply: &[u8]) {
        if reply.first() == Some(&b'-') {
            self.refused(args, reply);
        }
    }

    #[cold]
    fn refused<A: ArgvView + ?Sized>(&mut self, args: &A, reply: &[u8]) {
        let verb = String::from_utf8_lossy(args.get(0).unwrap_or_default()).into_owned();
        if reply.starts_with(b"-ERR unknown command") {
            self.unknown += 1;
            self.first_unknown.get_or_insert(verb);
        } else {
            self.failed += 1;
            let text = String::from_utf8_lossy(&reply[1..]).trim_end().to_owned();
            self.first_failed.get_or_insert((verb, text));
        }
    }

    /// One warning line per kind seen, naming where the records came from.
    pub(crate) fn report(&self, source: &str) {
        if let Some(verb) = &self.first_unknown {
            eprintln!(
                "kevy WARN: {source}: skipped {} record(s) naming a command this release does \
                 not know (the first was {verb}); a newer release wrote them",
                self.unknown
            );
        }
        if let Some((verb, text)) = &self.first_failed {
            eprintln!(
                "kevy WARN: {source}: {} record(s) were refused when replayed (the first: \
                 {verb} answered {text})",
                self.failed
            );
        }
    }
}
