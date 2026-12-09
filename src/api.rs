use crate::error::CliError;
use serde_json::Value;

pub struct Client {
    base_url: String,
    api_key: String,
}

impl Client {
    pub fn new(base_url: String, api_key: String) -> Self {
        Self { base_url, api_key }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url.trim_end_matches('/'))
    }

    fn auth(&self, req: ureq::Request) -> ureq::Request {
        req.set("Authorization", &format!("Bearer {}", self.api_key))
    }

    fn handle(resp: Result<ureq::Response, ureq::Error>) -> Result<Value, CliError> {
        match resp {
            Ok(r) => r
                .into_json::<Value>()
                .map_err(|e| CliError::Api(format!("bad JSON response: {e}"))),
            Err(ureq::Error::Status(code, r)) => {
                let body = r.into_string().unwrap_or_default();
                Err(CliError::Api(format!("HTTP {code}: {body}")))
            }
            Err(e) => Err(CliError::Api(format!("request failed: {e}"))),
        }
    }

    pub fn get(&self, path: &str) -> Result<Value, CliError> {
        let req = self.auth(ureq::get(&self.url(path)));
        Self::handle(req.call())
    }

    /// A `GET` whose JSON answer comes with a header the caller needs (the
    /// reservation list's `X-Next-Cursor`): the body and that header, if any.
    pub fn get_with_header(&self, path: &str, header: &str) -> Result<(Value, Option<String>), CliError> {
        let req = self.auth(ureq::get(&self.url(path)));
        match req.call() {
            Ok(r) => {
                let value = r.header(header).map(str::to_string);
                let body = r
                    .into_json::<Value>()
                    .map_err(|e| CliError::Api(format!("bad JSON response: {e}")))?;
                Ok((body, value))
            }
            Err(ureq::Error::Status(code, r)) => {
                let body = r.into_string().unwrap_or_default();
                Err(CliError::Api(format!("HTTP {code}: {body}")))
            }
            Err(e) => Err(CliError::Api(format!("request failed: {e}"))),
        }
    }

    /// A `GET` whose answer is not JSON (a CSV export): the body as text and
    /// the response's `Content-Disposition`, if any.
    pub fn get_text(&self, path: &str) -> Result<(String, Option<String>), CliError> {
        let req = self.auth(ureq::get(&self.url(path)));
        match req.call() {
            Ok(r) => {
                let disposition = r.header("Content-Disposition").map(str::to_string);
                let body = r
                    .into_string()
                    .map_err(|e| CliError::Api(format!("unreadable response: {e}")))?;
                Ok((body, disposition))
            }
            Err(ureq::Error::Status(code, r)) => {
                let body = r.into_string().unwrap_or_default();
                Err(CliError::Api(format!("HTTP {code}: {body}")))
            }
            Err(e) => Err(CliError::Api(format!("request failed: {e}"))),
        }
    }

    pub fn post(&self, path: &str, body: &Value) -> Result<Value, CliError> {
        let req = self.auth(ureq::post(&self.url(path)));
        Self::handle(req.send_json(body.clone()))
    }

    /// A `POST` with no body at all (a route whose body is optional, such as
    /// a claim reservation's commit: absent means everything held).
    pub fn post_empty(&self, path: &str) -> Result<Value, CliError> {
        let req = self.auth(ureq::post(&self.url(path)));
        Self::handle(req.call())
    }

    pub fn patch(&self, path: &str, body: &Value) -> Result<Value, CliError> {
        let req = self.auth(ureq::request("PATCH", &self.url(path)));
        Self::handle(req.send_json(body.clone()))
    }

    pub fn put(&self, path: &str, body: &Value) -> Result<Value, CliError> {
        let req = self.auth(ureq::put(&self.url(path)));
        Self::handle(req.send_json(body.clone()))
    }

    pub fn delete(&self, path: &str) -> Result<Value, CliError> {
        let req = self.auth(ureq::delete(&self.url(path)));
        Self::handle(req.call())
    }

    /// For servant's `DeleteNoContent` routes (replenish-config,
    /// threshold-config): a 2xx with no body, which `handle`'s `into_json`
    /// would otherwise reject as a JSON parse failure.
    pub fn delete_no_content(&self, path: &str) -> Result<(), CliError> {
        let req = self.auth(ureq::delete(&self.url(path)));
        match req.call() {
            Ok(_) => Ok(()),
            Err(ureq::Error::Status(code, r)) => {
                let body = r.into_string().unwrap_or_default();
                Err(CliError::Api(format!("HTTP {code}: {body}")))
            }
            Err(e) => Err(CliError::Api(format!("request failed: {e}"))),
        }
    }
}
