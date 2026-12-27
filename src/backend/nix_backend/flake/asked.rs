//! A finished local build is as good as ever while the signed cache can't be asked whether
//! it has the package by now. That needs an attempt in which only the network failed.
use super::super::hosted::got_no_answer;
use eyre::Result;
use jdix_nix_build::BuildError;
use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, Ordering};

/// One attempt to get one package from the signed cache.
#[derive(Default)]
pub(super) struct Asked {
    /// The cache refused something, or it promised something and failed to send it.
    refused: AtomicBool,
}

pub(super) struct Body<'a, R> {
    asked: &'a Asked,
    key: String,
    body: R,
}

impl Asked {
    /// Fetch `key`, from any thread. Requests overlap, so the error that the attempt ends
    /// with need not be the only one.
    pub(super) fn fetch<R: Read>(
        &self,
        key: &str,
        fetch: impl FnOnce(&str) -> io::Result<R>,
    ) -> io::Result<Body<'_, R>> {
        match fetch(key) {
            Ok(body) => Ok(Body {
                asked: self,
                key: key.to_owned(),
                body,
            }),
            Err(err) => {
                self.note(key, &err);
                Err(err)
            }
        }
    }

    fn note(&self, key: &str, err: &io::Error) {
        // The cache has a package whose archive it was asked for.
        if !(key.ends_with(".narinfo") && got_no_answer(err)) {
            self.refused.store(true, Ordering::Relaxed);
        }
    }

    /// Run the attempt. The flag is whether it failed only because the cache could not be
    /// asked. Then nothing that was received or is in the store was wrong.
    pub(super) fn run<T>(&self, attempt: impl FnOnce() -> Result<T>) -> (Result<T>, bool) {
        let (result, wrong) = jdix_core::checks::watch(attempt);
        let unanswered = wrong.is_none()
            && !self.refused.load(Ordering::Relaxed)
            && result.as_ref().is_err_and(is_unanswered);
        (result, unanswered)
    }
}

impl<R: Read> Read for Body<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.body.read(buf).map_err(|err| {
            if err.kind() == io::ErrorKind::Interrupted {
                return err;
            }
            self.asked.note(&self.key, &err);
            if got_no_answer(&err) {
                // jdix goes by the kind.
                return io::Error::new(io::ErrorKind::TimedOut, err);
            }
            err
        })
    }
}

fn is_unanswered(err: &eyre::Report) -> bool {
    err.chain()
        .any(|cause| match cause.downcast_ref::<BuildError>() {
            Some(BuildError::Cache(jdix_store::Error::Fetch { key, source })) => {
                key.ends_with(".narinfo") && got_no_answer(source)
            }
            _ => false,
        })
}

/// The result of using the finished build of `package` instead of asking the cache, which
/// failed with `no_answer`.
pub(super) fn instead<T>(package: &str, no_answer: &eyre::Report, build: Result<T>) -> Result<T> {
    // The errors around it repeat it and name only the hash of the package.
    let reason = no_answer.root_cause();
    match build {
        Ok(build) => {
            warn!(
                "the signed Nix cache can't be reached, so using the finished build of {package}: \
                 {reason}"
            );
            Ok(build)
        }
        Err(err) => Err(err.wrap_err(format!(
            "the signed Nix cache can't be reached ({reason}), and the finished build of \
             {package} can't be used instead"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::install::HttpStatus;
    use super::*;

    fn status(code: u16) -> io::Error {
        io::Error::other(HttpStatus(reqwest::StatusCode::from_u16(code).unwrap()))
    }

    fn failed(key: &str, source: io::Error) -> eyre::Report {
        let key = key.to_owned();
        eyre::Report::from(BuildError::from(jdix_store::Error::Fetch { key, source }))
            .wrap_err("context")
    }

    #[test]
    fn one_refusal_in_the_attempt_counts_in_any_order() {
        // What each request gets. The attempt ends with the error of the first or the last.
        let unanswered = |requests: &[(&str, u16)], last: bool| {
            let asked = Asked::default();
            let (result, unanswered) = asked.run(|| {
                std::thread::scope(|scope| {
                    for (key, code) in requests {
                        let get = || asked.fetch(key, |_| Err::<io::Empty, _>(status(*code)));
                        scope.spawn(move || assert!(get().is_err()));
                    }
                });
                let end = if last {
                    requests.last()
                } else {
                    requests.first()
                };
                let (key, code) = end.unwrap();
                Err::<(), _>(failed(key, status(*code)))
            });
            assert!(result.is_err());
            unanswered
        };
        for last in [false, true] {
            assert!(unanswered(&[("a.narinfo", 503)], last));
            assert!(unanswered(&[("a.narinfo", 503), ("b.narinfo", 429)], last));
            for wrong in [("b.narinfo", 401), ("b.narinfo", 403), ("nar/b.nar", 503)] {
                assert!(!unanswered(&[wrong], last), "{wrong:?}");
                assert!(!unanswered(&[("a.narinfo", 503), wrong], last), "{wrong:?}");
                assert!(!unanswered(&[wrong, ("a.narinfo", 503)], last), "{wrong:?}");
            }
        }
    }

    #[test]
    fn a_failed_check_or_another_error_is_no_missing_answer() {
        let outage = || failed("a.narinfo", status(503));
        let unanswered =
            |attempt: &dyn Fn() -> eyre::Report| Asked::default().run(|| Err::<(), _>(attempt())).1;
        assert!(unanswered(&outage));
        assert!(!unanswered(&|| {
            jdix_core::checks::refused("/nix/store/b: no valid trusted signature");
            outage()
        }));
        assert!(!unanswered(&|| eyre::eyre!("damaged")));
        assert!(!unanswered(&|| status(503).into()));
        assert!(!Asked::default().run(|| Ok(())).1);
    }

    #[test]
    fn an_answer_that_ends_early_is_wrong() -> Result<()> {
        struct Fails(Option<io::Error>);
        impl Read for Fails {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(self.0.take().unwrap())
            }
        }
        for (error, expected) in [
            (io::ErrorKind::UnexpectedEof.into(), false),
            (io::Error::other("cut"), false),
            // As a stand-in for a body that stalls.
            (status(503), true),
        ] {
            let asked = Asked::default();
            let (_, unanswered) = asked.run(|| {
                let body = asked.fetch("a.narinfo", |_| Ok(Fails(Some(error))));
                let error = io::read_to_string(body?).unwrap_err();
                // As jdix does.
                jdix_core::checks::judge("a.narinfo", &error);
                Err::<(), _>(failed("a.narinfo", error))
            });
            assert_eq!(unanswered, expected);
        }
        Ok(())
    }
}
