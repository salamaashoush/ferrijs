//! `WebSocket` connects as `fetch` does: through the same backend, under the same policy.

use std::sync::Arc;

use ferrijs_fetch::{Credentials, RedirectMode};
use ferrijs_std::web::websocket::{Answer, Answering, Connection, Dial};
use rquickjs::{Ctx, Result};

use super::{FetchBackend, FetchRequest};

pub(super) struct Through(pub Arc<dyn FetchBackend>);

impl Dial for Through {
  fn dial(&self, ctx: &Ctx<'_>, url: &url::Url, headers: Vec<(String, String)>) -> Result<Answering> {
    let net_guard = super::guard(ctx, &*self.0);
    if let Some(guard) = &net_guard {
      // Known at once, so the constructor throws it. The backend asks again.
      ferrijs_fetch::check_url(url, guard).map_err(|error| super::fetch_failure(ctx, error.into()))?;
    }
    let request = FetchRequest {
      url: url.to_string(),
      method: "GET".to_owned(),
      headers,
      body: ferrijs_fetch::Body::empty(),
      redirect: RedirectMode::Error,
      credentials: Credentials::Include,
      net_guard,
      timeout: None,
    };
    let backend = Arc::clone(&self.0);
    Ok(Box::pin(async move {
      let response = backend.fetch(request).await.map_err(|error| error.to_string())?;
      let connection = if response.status == 101 {
        let upgraded = response.body.into_upgraded().await.map_err(|error| error.to_string())?;
        Some(Box::new(upgraded) as Box<dyn Connection>)
      } else {
        None
      };
      Ok(Answer {
        status: response.status,
        headers: response.headers.into_pairs(),
        connection,
      })
    }))
  }
}
