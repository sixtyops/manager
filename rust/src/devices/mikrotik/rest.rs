use std::sync::Arc;

use reqwest::{Client, RequestBuilder, Response, StatusCode, header::WWW_AUTHENTICATE};
use serde::{Deserialize, de::DeserializeOwned};
use zeroize::Zeroizing;

use crate::read_contract::{
    Credential, Identity, ReadError, Target,
    tls::{self, PinVerifier, Refusal},
};

use super::read::{Link, Resource};

const MAX_BODY: usize = 1024 * 1024;

async fn send(request: RequestBuilder, verifier: &PinVerifier) -> Result<Response, ReadError> {
    request
        .send()
        .await
        .map_err(|_| match verifier.refusal.get() {
            Some(Refusal::Changed) => ReadError::CertificateChanged,
            Some(_) => ReadError::Tls,
            None => ReadError::Transport,
        })
}

pub(crate) async fn identify(
    client: &Client,
    base: &str,
    verifier: &PinVerifier,
) -> Result<bool, ReadError> {
    let response = send(client.get(format!("{base}/rest/system/identity")), verifier).await?;
    match response.status() {
        StatusCode::NOT_FOUND => Ok(false),
        StatusCode::UNAUTHORIZED => {
            // The manual specifies Basic auth. Qualify exact realms on CHR before fleet use.
            let mut challenges = response.headers().get_all(WWW_AUTHENTICATE).iter();
            let challenge = challenges.next().and_then(|header| header.to_str().ok());
            if challenges.next().is_none() && challenge == Some("Basic realm=\"RouterOS\"") {
                Ok(true)
            } else {
                Err(ReadError::Authentication)
            }
        }
        StatusCode::FORBIDDEN => Err(ReadError::Authentication),
        status if status.is_redirection() => Err(ReadError::Redirect),
        _ => Err(ReadError::InvalidResponse),
    }
}

pub(super) struct Rest<'a> {
    client: Client,
    base: String,
    verifier: Arc<PinVerifier>,
    credential: &'a Credential<'a>,
}

impl Rest<'_> {
    async fn get<T: DeserializeOwned>(&self, path: &'static str) -> Result<T, ReadError> {
        let data = self.body(path).await?;
        serde_json::from_slice(&data).map_err(|_| ReadError::InvalidResponse)
    }

    pub(super) async fn body(&self, path: &'static str) -> Result<Zeroizing<Vec<u8>>, ReadError> {
        let request = self
            .client
            .get(format!("{}/rest/{path}", self.base))
            .basic_auth(self.credential.username, Some(self.credential.password));
        let mut response = send(request, &self.verifier).await?;
        match response.status() {
            StatusCode::OK => (),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                return Err(ReadError::Authentication);
            }
            status if status.is_redirection() => return Err(ReadError::Redirect),
            _ => return Err(ReadError::InvalidResponse),
        }
        let mut data = Zeroizing::new(Vec::new());
        while let Some(chunk) = response.chunk().await.map_err(|_| ReadError::Transport)? {
            if chunk.len() > MAX_BODY - data.len() {
                return Err(ReadError::ResponseTooLarge);
            }
            data.extend_from_slice(&chunk);
        }
        Ok(data)
    }
}

#[derive(Deserialize)]
struct License {
    #[serde(rename = "system-id")]
    system_id: String,
}

#[derive(Deserialize)]
struct RouterBoard {
    #[serde(rename = "serial-number")]
    serial_number: String,
}

pub(super) async fn read(
    target: &Target<'_>,
    credential: &Credential<'_>,
) -> Result<Identity, ReadError> {
    let rest = open(target, credential).await?;
    rest.identity(target).await
}

pub(super) async fn open<'a>(
    target: &Target<'_>,
    credential: &'a Credential<'a>,
) -> Result<Rest<'a>, ReadError> {
    let (client, verifier) = tls::client(target.approved_pin)?;
    let base = format!("https://{}", target.address);
    if !identify(&client, &base, &verifier).await? {
        return Err(ReadError::IdentityMismatch);
    }
    Ok(Rest {
        client,
        base,
        verifier,
        credential,
    })
}

impl Rest<'_> {
    pub(super) async fn identity(&self, target: &Target<'_>) -> Result<Identity, ReadError> {
        let resource: Resource = self
            .get("system/resource?.proplist=board-name,platform,version")
            .await?;
        let board = resource.verify(target.expected, true)?;
        let id = if board.chr() {
            self.get::<License>("system/license?.proplist=system-id")
                .await?
                .system_id
        } else {
            self.get::<RouterBoard>("system/routerboard?.proplist=serial-number")
                .await?
                .serial_number
        };
        let mut identity = board.identity(&id, target.expected)?;
        let interfaces: Vec<Link> = self.get("interface/ethernet?.proplist=mac-address").await?;
        let neighbors: Vec<Link> = self
            .get("ip/neighbor?.proplist=mac-address,address,address4")
            .await?;
        identity.interface_macs = interfaces.iter().filter_map(Link::mac).collect();
        identity.peers = Some(neighbors.iter().filter_map(Link::peer).collect());
        Ok(identity)
    }
}
