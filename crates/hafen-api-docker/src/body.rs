//! Response bodies: complete up front, or one chunk that arrives later (so the headers can be
//! sent first, as Moby does for long-running requests like `wait`).

use std::convert::Infallible;
use std::future::Future as _;
use std::pin::Pin;
use std::task::{Context, Poll};

use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt as _, Full};
use hyper::body::{Body, Bytes, Frame};
use tokio::sync::oneshot;

/// Body of every API response.
pub type ApiBody = BoxBody<Bytes, Infallible>;

/// A body that is complete now.
pub fn full(bytes: impl Into<Bytes>) -> ApiBody {
    Full::new(bytes.into()).boxed()
}

/// A body of one chunk sent later through the returned sender. If the sender is dropped without
/// sending, the body ends empty. Dropping the body (client gone) closes the sender, which the
/// producer can watch with [`oneshot::Sender::closed`].
#[must_use]
pub fn deferred() -> (oneshot::Sender<Bytes>, ApiBody) {
    let (sender, receiver) = oneshot::channel();
    (sender, Deferred(Some(receiver)).boxed())
}

struct Deferred(Option<oneshot::Receiver<Bytes>>);

impl Body for Deferred {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        let Some(receiver) = self.0.as_mut() else {
            return Poll::Ready(None);
        };
        let polled = Pin::new(receiver).poll(cx);
        match polled {
            Poll::Pending => Poll::Pending,
            Poll::Ready(result) => {
                self.0 = None;
                Poll::Ready(result.ok().map(|bytes| Ok(Frame::data(bytes))))
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.0.is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn deferred_sends_one_chunk_later() {
        let (sender, body) = deferred();
        let collect = tokio::spawn(body.collect());
        sender
            .send(Bytes::from_static(b"done"))
            .expect("receiver alive");
        let bytes = collect.await.expect("task").expect("infallible").to_bytes();
        assert_eq!(bytes, "done");
    }

    #[tokio::test]
    async fn dropping_the_sender_ends_the_body_empty() {
        let (sender, body) = deferred();
        drop(sender);
        let bytes = body.collect().await.expect("infallible").to_bytes();
        assert!(bytes.is_empty());
    }

    #[tokio::test]
    async fn dropping_the_body_closes_the_sender() {
        let (mut sender, body) = deferred();
        drop(body);
        sender.closed().await;
    }
}
