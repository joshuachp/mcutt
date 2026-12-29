# mcutt

## Specification

You can find the specification at the following link:
[mqtt-v3.1.1](https://docs.oasis-open.org/mqtt/mqtt/v3.1.1/os/mqtt-v3.1.1-os.html).

## TLS

Both clients support TLS using [rustls](https://docs.rs/rustls), with the `rustls` feature. The
application creates the `ClientConfig` and enables a crypto provider in the features of `rustls`, for
example `aws_lc_rs` or `ring`. This one uses the certificates of the system, with
[rustls-platform-verifier](https://docs.rs/rustls-platform-verifier):

```rust
use std::sync::Arc;
use std::time::Duration;

use mcutt_tokio::rustls::ClientConfig;
use mcutt_tokio::{Connection, Tls};
use rustls_platform_verifier::ConfigVerifierExt;

let config = Arc::new(ClientConfig::with_platform_verifier()?);
let tls = Tls::new(config, "broker.example.com".try_into()?);

let mut connection =
    Connection::create_tls("broker.example.com:8883", Duration::from_secs(10), tls).await?;
```

The handshake is completed before `create_tls` returns, and the same settings are used by
`reconnect`.
