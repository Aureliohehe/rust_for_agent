use std::fmt;

use tokio::sync::watch;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CancelledError;

impl fmt::Display for CancelledError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Operation cancelled by user")
    }
}

impl std::error::Error for CancelledError {}

#[derive(Clone, Debug)]
pub struct CancellationToken {
    tx: std::sync::Arc<watch::Sender<bool>>,
}

impl Default for CancellationToken {
    fn default() -> Self {
        Self::new()
    }
}

impl CancellationToken {
    pub fn new() -> Self {
        let (tx, _) = watch::channel(false);
        Self {
            tx: std::sync::Arc::new(tx),
        }
    }

    pub fn cancel(&self) {
        self.tx.send_replace(true);
    }

    pub fn is_cancelled(&self) -> bool {
        *self.tx.borrow()
    }

    pub fn check(&self) -> Result<(), CancelledError> {
        if self.is_cancelled() {
            Err(CancelledError)
        } else {
            Ok(())
        }
    }

    pub async fn cancelled(&self) {
        let mut rx = self.tx.subscribe();
        if *rx.borrow() {
            return;
        }
        let _ = rx.changed().await;
    }

    pub fn child_token(&self) -> Self {
        let child = Self::new();
        if self.is_cancelled() {
            child.cancel();
            return child;
        }
        let parent = self.clone();
        let downstream = child.clone();
        tokio::spawn(async move {
            parent.cancelled().await;
            downstream.cancel();
        });
        child
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn notifies_waiters_on_cancel() {
        let token = CancellationToken::new();
        assert!(!token.is_cancelled());
        let early = token.clone();
        early.cancel();
        assert!(early.is_cancelled());
        early.cancelled().await;

        let token2 = CancellationToken::new();
        let waiter = token2.cancelled();
        token2.cancel();
        assert!(token2.is_cancelled());
        waiter.await;
        assert!(token2.check().is_err());
    }
}
