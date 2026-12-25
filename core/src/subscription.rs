//! Whether a login bills the subscription. Runs and `doctor` ask the provider in different places, but only this
//! module judges the answers, so `doctor` accepts exactly the logins that runs accept.
use crate::problem::Problem;
use crate::providers::{LoginStatus, Provider, SetupToken};
use crate::run_spec::Placement;
use std::collections::HashMap;

/// The login of a provider in one environment, which must be the subscription.
pub(crate) struct SubscriptionLogin {
    provider: &'static Provider,
    /// The setup token that this environment passes to the provider.
    setup_token: Option<&'static SetupToken>,
}

/// A place where the provider can be asked for its login.
pub(crate) trait StatusQuery {
    type Error;

    /// Runs the provider's status command in the login's environment, without the variables in `unset`.
    fn ask(&self, unset: &[&str]) -> impl Future<Output = Result<LoginStatus, Self::Error>> + Send;
}

/// What the provider answered, and why that login would not bill the subscription.
pub(crate) struct Verdict {
    pub status: LoginStatus,
    pub problem: Option<Problem>,
}

impl SubscriptionLogin {
    /// Refuses an environment that would bill an API key.
    pub fn required(
        provider: &'static Provider,
        env: &HashMap<String, String>,
    ) -> Result<Self, Problem> {
        let login = &provider.login;
        if let Some(problem) = (login.environment_problem)(env) {
            return Err(problem);
        }
        let setup_token = login.setup_token.as_ref();
        Ok(Self {
            provider,
            setup_token: setup_token.filter(|token| env.contains_key(token.variable)),
        })
    }

    /// `placement` only serves the advice in the problem.
    pub async fn verify<Q: StatusQuery>(
        &self,
        placement: &Placement,
        query: &Q,
    ) -> Result<Verdict, Q::Error> {
        let status = query.ask(&[]).await?;
        let mut problem = self.provider.login_problem(placement, &status);
        if problem.is_some() && self.uses_setup_token(&status, query).await? {
            problem = None;
        }
        Ok(Verdict { status, problem })
    }

    /// Whether the login in `status` is the setup token of this environment.
    async fn uses_setup_token<Q: StatusQuery>(
        &self,
        status: &LoginStatus,
        query: &Q,
    ) -> Result<bool, Q::Error> {
        let Some(token) = self.setup_token.filter(|token| (token.is_shown)(status)) else {
            return Ok(false);
        };
        let without = query.ask(&[token.variable]).await?;
        Ok((token.is_absent)(&without))
    }
}
