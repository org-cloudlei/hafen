//! Response bodies: complete up front, one chunk that arrives later (so the headers can be
//! sent first, as Moby does for long-running requests like `wait`), or a stream of chunks (the
//! JSON progress messages of a pull, the tar of `docker save`).

use std::convert::Infallible;
use std::future::Future as _;
use std::pin::Pin;
use std::task::{Context, Poll};

use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt as _, Full};
use hyper::body::{Body, Bytes, Frame};
use tokio::sync::{mpsc, oneshot};

/// Why a streamed body broke off; the server then aborts the connection instead of ending the
/// body, so the client sees a failed transfer rather than a truncated one.
pub type BodyError = Box<dyn std::error::Error + Send + Sync>;

/// Body of every API response.
pub type ApiBody = BoxBody<Bytes, BodyError>;

fn infallible(never: Infallible) -> BodyError {
    match never {}
}

/// A body that is complete now.
pub fn full(bytes: impl Into<Bytes>) -> ApiBody {
    Full::new(bytes.into()).map_err(infallible).boxed()
}

/// A body of one chunk sent later through the returned sender. If the sender is dropped without
/// sending, the body ends empty. Dropping the body (client gone) closes the sender, which the
/// producer can watch with [`oneshot::Sender::closed`].
#[must_use]
pub fn deferred() -> (oneshot::Sender<Bytes>, ApiBody) {
    let (sender, receiver) = oneshot::channel();
    (sender, Deferred(Some(receiver)).map_err(infallible).boxed())
}

/// A body of the chunks sent through the returned sender, each sent to the client as soon as it
/// arrives; the body ends when the sender is dropped. Dropping the body (client gone) closes the
/// sender, so sending fails and the producer can stop.
#[must_use]
pub fn stream(buffer: usize) -> (mpsc::Sender<Bytes>, ApiBody) {
    let (sender, receiver) = mpsc::channel(buffer);
    (sender, Streamed(receiver).map_err(infallible).boxed())
}

/// Like [`stream`], but an `Err` chunk aborts the body: the response is cut off so the client
/// notices (`docker save` must not write a truncated archive). Nothing after it is sent.
#[must_use]
pub fn fallible_stream(buffer: usize) -> (mpsc::Sender<Result<Bytes, BodyError>>, ApiBody) {
    let (sender, receiver) = mpsc::channel(buffer);
    (sender, FallibleStreamed(Some(receiver)).boxed())
}

struct FallibleStreamed(Option<mpsc::Receiver<Result<Bytes, BodyError>>>);

impl Body for FallibleStreamed {
    type Data = Bytes;
    type Error = BodyError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BodyError>>> {
        let Some(receiver) = self.0.as_mut() else {
            return Poll::Ready(None);
        };
        match receiver.poll_recv(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Some(Ok(bytes))) => Poll::Ready(Some(Ok(Frame::data(bytes)))),
            Poll::Ready(Some(Err(error))) => {
                self.0 = None;
                Poll::Ready(Some(Err(error)))
            }
            Poll::Ready(None) => {
                self.0 = None;
                Poll::Ready(None)
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.0.is_none()
    }
}

struct Streamed(mpsc::Receiver<Bytes>);

impl Body for Streamed {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        self.0
            .poll_recv(cx)
            .map(|chunk| chunk.map(|bytes| Ok(Frame::data(bytes))))
    }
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
    async fn streams_chunks_until_the_sender_is_dropped() {
        let (sender, body) = stream(4);
        let collect = tokio::spawn(body.collect());
        for chunk in ["a", "b", "c"] {
            sender
                .send(Bytes::from(chunk))
                .await
                .expect("receiver alive");
        }
        drop(sender);
        let bytes = collect.await.expect("task").expect("infallible").to_bytes();
        assert_eq!(bytes, "abc");
    }

    #[tokio::test]
    async fn dropping_a_streamed_body_fails_the_sender() {
        let (sender, body) = stream(1);
        drop(body);
        assert!(sender.send(Bytes::from("x")).await.is_err());
    }

    #[tokio::test]
    async fn a_failed_chunk_aborts_the_body() {
        let (sender, body) = fallible_stream(4);
        sender.send(Ok(Bytes::from("a"))).await.expect("open");
        sender.send(Err("broke".into())).await.expect("open");
        let collected = body.collect().await;
        assert_eq!(
            collected.err().map(|e| e.to_string()).as_deref(),
            Some("broke")
        );
    }

    #[tokio::test]
    async fn dropping_the_body_closes_the_sender() {
        let (mut sender, body) = deferred();
        drop(body);
        sender.closed().await;
    }
}
