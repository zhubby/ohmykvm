//! Socket write deadlines apply even when HTTP backpressure stops body polling.
use axum_server::accept::Accept;
use std::{
    future::{Future, Ready, ready},
    io,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::time::Sleep;

#[derive(Clone, Copy)]
pub struct WriteTimeoutAcceptor(pub Duration);

impl<S> Accept<TcpStream, S> for WriteTimeoutAcceptor {
    type Stream = WriteTimeout<TcpStream>;
    type Service = S;
    type Future = Ready<io::Result<(Self::Stream, S)>>;

    fn accept(&self, stream: TcpStream, service: S) -> Self::Future {
        // Send small control acknowledgements immediately, including under TLS.
        ready(
            stream
                .set_nodelay(true)
                .map(|()| (WriteTimeout::new(stream, self.0), service)),
        )
    }
}

pub struct WriteTimeout<I> {
    inner: I,
    duration: Duration,
    deadline: Option<Pin<Box<Sleep>>>,
    failed: bool,
}

impl<I> WriteTimeout<I> {
    fn new(inner: I, duration: Duration) -> Self {
        Self {
            inner,
            duration,
            deadline: None,
            failed: false,
        }
    }

    fn expired(&mut self, cx: &mut Context<'_>) -> bool {
        self.failed |= self
            .deadline
            .as_mut()
            .is_some_and(|timer| timer.as_mut().poll(cx).is_ready());
        self.failed
    }

    fn result<T>(
        &mut self,
        cx: &mut Context<'_>,
        result: Poll<io::Result<T>>,
    ) -> Poll<io::Result<T>> {
        if result.is_ready() {
            self.deadline = None;
        } else {
            self.deadline
                .get_or_insert_with(|| Box::pin(tokio::time::sleep(self.duration)));
            if self.expired(cx) {
                return Poll::Ready(Err(write_timeout()));
            }
        }
        result
    }
}

fn write_timeout() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "socket write deadline exceeded")
}

impl<I: AsyncRead + Unpin> AsyncRead for WriteTimeout<I> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl<I: AsyncWrite + Unpin> AsyncWrite for WriteTimeout<I> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.expired(cx) {
            return Poll::Ready(Err(write_timeout()));
        }
        let result = Pin::new(&mut this.inner).poll_write(cx, buf);
        this.result(cx, result)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.expired(cx) {
            return Poll::Ready(Err(write_timeout()));
        }
        let result = Pin::new(&mut this.inner).poll_flush(cx);
        if result.is_pending() {
            this.result(cx, result)
        } else {
            result
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.expired(cx) {
            return Poll::Ready(Err(write_timeout()));
        }
        let result = Pin::new(&mut this.inner).poll_shutdown(cx);
        this.result(cx, result)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.expired(cx) {
            return Poll::Ready(Err(write_timeout()));
        }
        let result = Pin::new(&mut this.inner).poll_write_vectored(cx, bufs);
        this.result(cx, result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test(start_paused = true)]
    async fn blocked_socket_times_out_without_body_polling() {
        let (writer, _reader) = tokio::io::duplex(1);
        let mut writer = WriteTimeout::new(writer, Duration::from_secs(1));
        writer.write_all(b"a").await.unwrap();
        assert_eq!(
            writer.write_all(b"b").await.unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        assert_eq!(
            writer.write_all(b"c").await.unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
    }

    #[tokio::test(start_paused = true)]
    async fn successful_progress_resets_deadline_and_idle_sockets_are_allowed() {
        let (writer, mut reader) = tokio::io::duplex(2);
        let mut writer = WriteTimeout::new(writer, Duration::from_secs(1));
        writer.write_all(b"ab").await.unwrap();
        let task = tokio::spawn(async move {
            writer.write_all(b"c").await.unwrap();
            writer
        });
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_millis(500)).await;
        let mut byte = [0];
        reader.read_exact(&mut byte).await.unwrap();
        let mut writer = task.await.unwrap();
        tokio::time::advance(Duration::from_secs(2)).await;
        reader.read_exact(&mut byte).await.unwrap();
        writer.write_all(b"d").await.unwrap();
    }
}
