use spin_core::wasmtime;

pub fn producer<T: Send + Sync + 'static>(rx: tokio::sync::mpsc::Receiver<T>) -> StreamProducer<T> {
    StreamProducer { rx }
}

pub struct StreamProducer<T> {
    rx: tokio::sync::mpsc::Receiver<T>,
}

impl<D, T: Send + Sync + 'static> wasmtime::component::StreamProducer<D> for StreamProducer<T> {
    type Item = T;

    type Buffer = wasmtime::component::VecBuffer<Self::Item>;

    fn poll_produce<'a>(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        store: wasmtime::StoreContextMut<'a, D>,
        mut destination: wasmtime::component::Destination<'a, Self::Item, Self::Buffer>,
        finish: bool,
    ) -> std::task::Poll<wasmtime::Result<wasmtime::component::StreamResult>> {
        use std::task::Poll;
        use tokio::sync::mpsc::error::TryRecvError;
        use wasmtime::component::StreamResult;

        const MIN_BATCH_ITEMS: usize = 16;
        const MAX_BATCH_ITEMS: usize = 32;

        let remaining = destination.remaining(store)?;
        if remaining.is_some_and(|r| r == 0) {
            return Poll::Ready(Ok(StreamResult::Completed));
        }

        let rx = &mut self.get_mut().rx;
        match rx.poll_recv(cx) {
            Poll::Ready(None) => Poll::Ready(Ok(StreamResult::Dropped)),
            Poll::Pending => {
                if finish {
                    Poll::Ready(Ok(StreamResult::Cancelled))
                } else {
                    Poll::Pending
                }
            }
            Poll::Ready(Some(first)) => {
                // Component-model streams retain any items beyond the reader's
                // immediate capacity and use them for later reads. Drain a small
                // bounded batch so row-oriented guests do not pay a host ABI
                // round trip for every row. The input channels are already
                // bounded, so this does not materially increase buffering.
                let capacity = remaining
                    .unwrap_or(MAX_BATCH_ITEMS)
                    .clamp(MIN_BATCH_ITEMS, MAX_BATCH_ITEMS);
                let mut items = Vec::with_capacity(capacity);
                items.push(first);
                let mut closed = false;
                while items.len() < capacity {
                    match rx.try_recv() {
                        Ok(item) => items.push(item),
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => {
                            closed = true;
                            break;
                        }
                    }
                }
                destination.set_buffer(items.into());
                // Wasmtime delivers the buffered items before observing this drop signal.
                Poll::Ready(Ok(if closed {
                    StreamResult::Dropped
                } else {
                    StreamResult::Completed
                }))
            }
        }
    }
}
