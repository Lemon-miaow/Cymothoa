use control::ControlError;
use thiserror::Error;

/// A failed check, with the checks that had already passed.
#[derive(Debug, Error)]
#[error("{check}: {cause} (passed before it: {passed:?})")]
pub struct SelftestError {
    check: &'static str,
    cause: CheckError,
    passed: Vec<&'static str>,
}

#[derive(Debug, Error)]
pub(crate) enum CheckError {
    #[error("control error: {0}")]
    Control(#[from] ControlError),
    #[error("{0}")]
    Assertion(String),
}

pub(crate) fn fail<T>(detail: impl Into<String>) -> Result<T, CheckError> {
    Err(CheckError::Assertion(detail.into()))
}

#[derive(Default)]
pub(crate) struct CheckLog {
    passed: Vec<&'static str>,
}

impl CheckLog {
    pub(crate) async fn run<T>(
        &mut self,
        check: &'static str,
        verify: impl Future<Output = Result<T, CheckError>>,
    ) -> Result<T, SelftestError> {
        let value = verify.await.map_err(|cause| SelftestError {
            check,
            cause,
            passed: self.passed.clone(),
        })?;
        self.passed.push(check);
        Ok(value)
    }

    pub(crate) fn into_passed(self) -> Vec<&'static str> {
        self.passed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_failed_check_names_itself_and_what_passed_before() {
        let mut log = CheckLog::default();
        log.run("first", async { Ok(()) })
            .await
            .expect("first check passes");
        let err = log
            .run("second", async { fail::<()>("no reply") })
            .await
            .expect_err("second check fails");
        assert_eq!(
            err.to_string(),
            r#"second: no reply (passed before it: ["first"])"#
        );
    }
}
