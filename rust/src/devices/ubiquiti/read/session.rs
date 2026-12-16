use reqwest::header::CONTENT_TYPE;

use crate::{
    firmware::protocol::Step,
    read_contract::{Credential, ExpectedIdentity, ReadError},
};

use super::{
    Reader, Result, TOKEN, WaveReadError, WaveReadOutcome, firmware::Work, json_key_summary,
};

use super::{Device, Model, nested_key_summary, verify_model};

impl Reader<'_> {
    pub(super) async fn verify_public(&self, expected: &ExpectedIdentity) -> Result<()> {
        let (model, public_bytes) = self.get::<Device<Model>>("/public/device", None).await?;
        if let Err(error) = verify_model(&model.identification, expected) {
            tracing::warn!(
                step = "public_device",
                reason = %error,
                keys = %json_key_summary(&public_bytes),
                detail_keys = %nested_key_summary(&public_bytes, &["identification"]),
                "ubiquiti.read_rejected"
            );
            return Err(error);
        }
        Ok(())
    }

    pub(super) async fn session<G: Future<Output = bool> + Send>(
        &self,
        credential: &Credential<'_>,
        expected: &ExpectedIdentity,
        work: Option<Work<'_, G>>,
    ) -> Result<WaveReadOutcome> {
        let payload = serde_json::to_vec(credential).map_err(|_| ReadError::Authentication)?;
        let reply = self
            .send(
                self.client
                    .post(self.url("/user/login"))
                    .header(CONTENT_TYPE, "application/json")
                    .body(payload),
            )
            .await?;
        let token = reply
            .headers()
            .get(TOKEN)
            .filter(|value| !value.is_empty())
            .cloned()
            .map(|mut value| {
                value.set_sensitive(true);
                value
            });
        let status = reply.status().as_u16();
        let result = async {
            let bytes = match Self::json(reply, false, self.work_deadline).await {
                Ok(bytes) => bytes,
                Err(error) => {
                    tracing::warn!(
                        step = "login",
                        reason = %error,
                        status = status,
                        has_token = token.is_some(),
                        keys = "",
                        "ubiquiti.read_rejected"
                    );
                    return Err(error);
                }
            };
            let Some(token) = token.as_ref() else {
                tracing::warn!(
                    step = "login",
                    reason = "missing_token",
                    status = status,
                    has_token = false,
                    keys = %json_key_summary(&bytes),
                    "ubiquiti.read_rejected"
                );
                return Err(ReadError::Authentication.into());
            };
            let outcome = self.read(token, expected).await?;
            if let Some(work) = work {
                let WaveReadOutcome::Verified { identity, .. } = &outcome else {
                    return Err(ReadError::IdentityMismatch.into());
                };
                if !matches!(work.step, Step::Verify)
                    && !crate::firmware::protocol::version::matches(
                        "ubiquiti",
                        work.versions.starting,
                        &identity.firmware,
                    )
                {
                    return Err(ReadError::IdentityMismatch.into());
                }
                work.run(self, token).await?;
            }
            Ok(outcome)
        }
        .await;
        let logout = if let Some(token) = token {
            self.logout(token).await
        } else {
            Ok(())
        };
        match result {
            Ok(outcome) => logout.map(|()| outcome),
            Err(error @ WaveReadError::Read(ReadError::SessionExpired)) => logout.and(Err(error)),
            Err(error) => Err(error),
        }
    }
}
