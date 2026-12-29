# mcutt

## Specification

You can find the specification at the following link:
[mqtt-v3.1.1](https://docs.oasis-open.org/mqtt/mqtt/v3.1.1/os/mqtt-v3.1.1-os.html).

## Usage

There are two clients with the same API: `mcutt-sync`, that uses the sockets of the standard library,
and `mcutt-tokio`. The client is created by a builder, and then connected with the URL of the broker:

```rust
use std::time::Duration;

use mcutt_tokio::{BrokerUrl, Client, MemoryStore};

let broker: BrokerUrl = "mqtt://broker.example.com".parse()?;

let mut client = Client::builder("client-id")
    .store(MemoryStore::new())
    .without_tls()
    .timeout(Duration::from_secs(10))
    .build()?;

client.connect(&broker).await?.error_for_code()?;
```

Two choices are required, or it doesn't compile:

- The store that keeps the packets until they are acknowledged. With a `MemoryStore` they are lost
  when the application exits.
- If the client uses TLS, with `tls_config` or `without_tls`.

The settings are kept by the client. When the connection is lost, call `connect` again.

| Scheme  | Transport | Default port |
| ------- | --------- | ------------ |
| `mqtt`  | TCP       | 1883         |
| `mqtts` | TLS       | 8883         |

The username and password of a URL are not sent by themselves, pass them to the builder:

```rust
let broker: BrokerUrl = "mqtts://user:pass@broker.example.com".parse()?;
let mut builder = Client::builder("client-id")
    .store(MemoryStore::new())
    .tls_config(config);

if let (Some(username), Some(password)) = (broker.username(), broker.password()) {
    builder = builder.username_password(username, password);
}
```

## TLS

Both clients support TLS using [rustls](https://docs.rs/rustls), with the `rustls` feature. The
application creates the `ClientConfig` and enables a crypto provider in the features of `rustls`, for
example `aws_lc_rs` or `ring`. This one uses the certificates of the system, with
[rustls-platform-verifier](https://docs.rs/rustls-platform-verifier):

```rust
use std::sync::Arc;

use mcutt_tokio::rustls::ClientConfig;
use mcutt_tokio::{BrokerUrl, Client, MemoryStore};
use rustls_platform_verifier::ConfigVerifierExt;

let broker: BrokerUrl = "mqtts://broker.example.com".parse()?;
let config = Arc::new(ClientConfig::with_platform_verifier()?);

let mut client = Client::builder("client-id")
    .store(MemoryStore::new())
    .tls_config(config)
    .build()?;

client.connect(&broker).await?.error_for_code()?;
```

The certificate of the broker must be valid for the host of the URL. An `mqtts` URL is an error for a
client created with `without_tls`. An `mqtt` URL is never encrypted, even with `tls_config`.
