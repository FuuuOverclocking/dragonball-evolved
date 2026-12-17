#[cfg(feature = "serde")]
use std::marker::PhantomData;

#[cfg(feature = "serde")]
use crate::helpers::fd::{Fds, SplitFd};
use crate::{ApiError, ApiErrorKind, ApiResult};

/// Obligation to reply to one VMM request exactly once.
///
/// [`Self::send`] and [`Self::reject`] consume the token, so a request is answered at most once.
/// Dropping an unanswered token still replies with [`ApiErrorKind::ReplyDropped`], so a request
/// that reached the VMM is answered at least once; debug builds also treat such a drop outside
/// unwinding as a bug. [`Self::discard`] releases a token whose request never reached the VMM.
pub struct ReplyToken<T> {
    sender: Option<oneshot::Sender<T>>,
    reject: fn(ApiError) -> T,
}

impl<T> From<oneshot::Sender<ApiResult<T>>> for ReplyToken<ApiResult<T>> {
    fn from(sender: oneshot::Sender<ApiResult<T>>) -> Self {
        Self {
            sender: Some(sender),
            reject: Err,
        }
    }
}

impl<T> ReplyToken<T> {
    pub fn send(mut self, value: T) {
        if let Some(sender) = self.sender.take() {
            let _ = sender.send(value);
        }
    }

    pub fn reject(self, error: ApiError) {
        let value = (self.reject)(error);
        self.send(value);
    }

    /// Releases a token whose request was never delivered to the VMM, closing the reply channel.
    pub fn discard(mut self) {
        self.sender = None;
    }
}

impl<T> Drop for ReplyToken<T> {
    fn drop(&mut self) {
        if let Some(sender) = self.sender.take() {
            let error = ApiError::new(
                ApiErrorKind::ReplyDropped,
                "the VMM released the request without replying",
            );
            let _ = sender.send((self.reject)(error));
            debug_assert!(
                std::thread::panicking(),
                "a VMM request was dropped without a reply"
            );
        }
    }
}

#[cfg(feature = "serde")]
#[derive(Debug)]
pub struct SerializedReply {
    pub value: serde_json::Value,
    pub fds: Fds,
}

/// Distinguishes an explicit operation rejection from failure to deliver its reply.
#[cfg(feature = "serde")]
#[derive(Debug)]
pub enum SerializedReplyError {
    /// The operation's diagnostic has already been flattened at the API boundary.
    Operation(crate::ApiError),
    /// The reply sender disappeared before delivering a value.
    Disconnected(oneshot::RecvError),
    /// Splitting descriptors or serializing the reply failed.
    Encoding(Box<dyn std::error::Error + Send + Sync>),
}

#[cfg(feature = "serde")]
impl std::fmt::Display for SerializedReplyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Operation(error) => std::fmt::Display::fmt(error, f),
            Self::Disconnected(error) => std::fmt::Display::fmt(error, f),
            Self::Encoding(error) => std::fmt::Display::fmt(error, f),
        }
    }
}

#[cfg(feature = "serde")]
impl std::error::Error for SerializedReplyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Operation(_) => None,
            Self::Disconnected(error) => Some(error),
            Self::Encoding(error) => Some(error.as_ref()),
        }
    }
}

#[cfg(feature = "serde")]
impl From<serde_json::Error> for SerializedReplyError {
    fn from(error: serde_json::Error) -> Self {
        Self::Encoding(error.into())
    }
}

#[cfg(feature = "serde")]
pub type SerializedReplyWaiter =
    std::pin::Pin<Box<dyn Future<Output = Result<SerializedReply, SerializedReplyError>> + Send>>;

#[cfg(feature = "serde")]
pub(crate) fn into_request<P, T: Send + 'static, R>(
    parameters: P,
    request: impl FnOnce(P, ReplyToken<T>) -> R,
    serialize: fn(T) -> Result<SerializedReply, SerializedReplyError>,
) -> (R, SerializedReplyWaiter)
where
    ReplyToken<T>: From<oneshot::Sender<T>>,
{
    let (sender, receiver) = oneshot::channel();
    let request = request(parameters, sender.into());
    let waiter = Box::pin(async move {
        let value = receiver.await.map_err(SerializedReplyError::Disconnected)?;
        serialize(value)
    });
    (request, waiter)
}

#[cfg(feature = "serde")]
pub(crate) trait SerializeReply<T> {
    fn serialize_reply(self, value: T) -> Result<SerializedReply, SerializedReplyError>;
}

// Autoref selects the ordinary-reply fallback without overlapping ApiResult.
#[cfg(feature = "serde")]
impl<T: serde::Serialize + SplitFd> SerializeReply<T> for &PhantomData<T> {
    fn serialize_reply(self, mut value: T) -> Result<SerializedReply, SerializedReplyError> {
        let fds = value
            .split_fd()
            .map_err(|error| SerializedReplyError::Encoding(error.into()))?;
        Ok(SerializedReply {
            value: serde_json::to_value(value).map_err(SerializedReplyError::from)?,
            fds,
        })
    }
}

#[cfg(feature = "serde")]
impl<T: serde::Serialize + SplitFd> SerializeReply<crate::ApiResult<T>>
    for PhantomData<crate::ApiResult<T>>
{
    fn serialize_reply(
        self,
        value: crate::ApiResult<T>,
    ) -> Result<SerializedReply, SerializedReplyError> {
        (&PhantomData::<T>).serialize_reply(value.map_err(SerializedReplyError::Operation)?)
    }
}

#[cfg(test)]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};

    use super::*;
    use crate::RawVmmOp;
    use crate::lifecycle::Build;

    #[test]
    fn send_and_reject_consume_the_token() {
        let (sender, receiver) = oneshot::channel::<ApiResult<u8>>();
        ReplyToken::from(sender).send(Ok(7));
        assert_eq!(receiver.recv().unwrap(), Ok(7));

        let error = ApiError::new(ApiErrorKind::InvalidState, "not now");
        let (request, receiver) = Build.into_vmm_request();
        request.reject(error.clone());
        assert_eq!(receiver.recv().unwrap(), Err(error));
    }

    #[test]
    fn dropping_an_unanswered_token_still_replies() {
        let (request, receiver) = Build.into_vmm_request();
        let dropped = catch_unwind(AssertUnwindSafe(|| drop(request)));
        assert_eq!(dropped.is_err(), cfg!(debug_assertions));
        let error = receiver.recv().unwrap().unwrap_err();
        assert_eq!(error.kind(), ApiErrorKind::ReplyDropped);
    }

    #[test]
    fn discarding_an_undelivered_request_closes_the_channel_silently() {
        let (request, receiver) = Build.into_vmm_request();
        request.discard();
        assert!(receiver.recv().is_err());
    }
}
