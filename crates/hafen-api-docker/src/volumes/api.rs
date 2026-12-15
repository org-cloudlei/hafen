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

fn parse_body(request: &ApiRequest) -> Result<CreateBody, Error> {
    if request.body.is_empty() {
        return Ok(CreateBody::default());
    }
    serde_json::from_slice(&request.body)
        .map_err(|error| Error::InvalidParameter(format!("invalid JSON: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;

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
