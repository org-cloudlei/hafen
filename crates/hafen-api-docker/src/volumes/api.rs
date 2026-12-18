//! The volume endpoints as HTTP: `GET /volumes`, `POST /volumes/create`,
//! `GET|DELETE /volumes/{name}` and `POST /volumes/prune`.

use hyper::{Method, StatusCode};

use super::{CreateBody, Error, VolumeRuntime, Volumes};
use crate::query::Query;
use crate::{ApiRequest, ApiResponse, error_response, json_response};

/// A volume endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route<'a> {
    List,
    Create,
    Prune,
    Inspect(&'a str),
    Remove(&'a str),
    /// `PUT /volumes/{name}`: updates cluster volumes only.
    Update(&'a str),
}

impl<'a> Route<'a> {
    /// The volume endpoint `method` + `path` names, if any.
    #[must_use]
    pub fn parse(method: &Method, path: &'a str) -> Option<Self> {
        let rest = path.strip_prefix("/volumes")?;
        match (method, rest) {
            (&Method::GET, "" | "/") => Some(Self::List),
            (&Method::POST, "/create") => Some(Self::Create),
            (&Method::POST, "/prune") => Some(Self::Prune),
            (_, rest) => {
                let name = rest.strip_prefix('/').filter(|n| !n.is_empty())?;
                if name.contains('/') {
                    return None;
                }
                match *method {
                    Method::GET => Some(Self::Inspect(name)),
                    Method::DELETE => Some(Self::Remove(name)),
                    Method::PUT => Some(Self::Update(name)),
                    _ => None,
                }
            }
        }
    }
}

fn volume_error(error: &Error) -> ApiResponse {
    let status = match error {
        Error::NotFound(_) => StatusCode::NOT_FOUND,
        Error::Conflict(_) => StatusCode::CONFLICT,
        Error::InvalidParameter(_) => StatusCode::BAD_REQUEST,
        Error::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    error_response(status, error.to_string())
}

/// Answers one volume request.
pub(crate) async fn handle<R: VolumeRuntime>(
    volumes: &Volumes<R>,
    route: Route<'_>,
    request: &ApiRequest,
) -> ApiResponse {
    let query = Query::parse(request.query.as_deref());
    let result = match route {
        Route::List => volumes
            .list(&query)
            .await
            .map(|list| json_response(StatusCode::OK, &list)),
        Route::Create => match parse_body(request) {
            Ok(body) => volumes
                .create(body)
                .await
                .map(|volume| json_response(StatusCode::CREATED, &volume)),
            Err(error) => Err(error),
        },
        Route::Prune => volumes
            .prune(&query)
            .await
            .map(|report| json_response(StatusCode::OK, &report)),
        Route::Inspect(name) => volumes
            .inspect(name)
            .await
            .map(|volume| json_response(StatusCode::OK, &volume)),
        Route::Remove(name) => volumes
            .remove(name, query.bool("force"))
            .await
            .map(|()| crate::no_content()),
        Route::Update(_) => Err(Error::InvalidParameter(
            "volume update is only supported for cluster volumes: this node is not a swarm \
             manager"
                .to_owned(),
        )),
    };
    result.unwrap_or_else(|error| volume_error(&error))
}

/// The body as Moby's `httputils.ReadJSON` reads it (`Content-Type`, Go's error texts); an
/// empty body creates an anonymous volume.
fn parse_body(request: &ApiRequest) -> Result<CreateBody, Error> {
    crate::read_json(request)
        .map(Option::unwrap_or_default)
        .map_err(|error| Error::InvalidParameter(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_bodies_are_read_like_moby() {
        // Moby's TestVolumesInvalidJSON.
        let request = |body: &str, content_type: &str| {
            let mut request = ApiRequest::new(Method::POST, "/volumes/create");
            request.body = hyper::body::Bytes::copy_from_slice(body.as_bytes());
            request.content_type = Some(content_type.to_owned());
            request
        };
        let error = |body, content_type| {
            parse_body(&request(body, content_type))
                .expect_err("invalid")
                .to_string()
        };
        assert_eq!(
            error("{}", "text/plain"),
            "unsupported Content-Type header (text/plain): must be 'application/json'"
        );
        assert_eq!(
            error("{invalid json", "application/json"),
            "invalid JSON: invalid character 'i' looking for beginning of object key string"
        );
        assert_eq!(
            error("{} trailing content", "application/json"),
            "unexpected content after JSON"
        );
        assert!(parse_body(&request("", "application/json")).is_ok());
        assert_eq!(
            parse_body(&request(r#"{"Name": "x"}"#, "application/json"))
                .expect("valid")
                .name,
            "x"
        );
    }

    #[test]
    fn routes() {
        assert_eq!(Route::parse(&Method::GET, "/volumes"), Some(Route::List));
        assert_eq!(
            Route::parse(&Method::POST, "/volumes/create"),
            Some(Route::Create)
        );
        assert_eq!(
            Route::parse(&Method::POST, "/volumes/prune"),
            Some(Route::Prune)
        );
        assert_eq!(
            Route::parse(&Method::GET, "/volumes/data"),
            Some(Route::Inspect("data"))
        );
        assert_eq!(
            Route::parse(&Method::DELETE, "/volumes/data"),
            Some(Route::Remove("data"))
        );
        assert_eq!(Route::parse(&Method::GET, "/volumes/a/b"), None);
        assert_eq!(Route::parse(&Method::POST, "/volumes/data"), None);
        assert_eq!(Route::parse(&Method::GET, "/volumesx"), None);
    }
}
