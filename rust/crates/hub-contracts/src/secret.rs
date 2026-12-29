use std::fmt;
use zeroize::{ZeroizeOnDrop, Zeroizing};

/// A credential held in memory. It has no `Display` nor `Serialize`, and `Debug` prints a fixed text.
#[derive(Clone)]
pub struct Secret(Zeroizing<String>);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(Zeroizing::new(value.into()))
    }

    /// The only access to the value; keep the result out of logs and responses.
    pub fn expose(&self) -> &str {
        self.0.as_str()
    }
}

impl ZeroizeOnDrop for Secret {}

impl fmt::Debug for Secret {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Secret([redacted])")
    }
}

#[cfg(test)]
mod tests {
    use super::Secret;
    use zeroize::ZeroizeOnDrop;

    fn requires_zeroize_on_drop<T: ZeroizeOnDrop>() {}

    #[test]
    fn secrets_zeroize_on_drop_and_redact_debug() {
        requires_zeroize_on_drop::<Secret>();
        let secret = Secret::new("do-not-print");
        assert_eq!(format!("{secret:?}"), "Secret([redacted])");
    }
}
