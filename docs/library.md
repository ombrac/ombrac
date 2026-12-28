# Rust Library

The client can be part of another Rust program. It takes the same [configuration](./configuration.md#client) as `ombrac-client`.

```bash
cargo add ombrac-client --features endpoint-socks,datagram
cargo add tokio --features macros,rt-multi-thread,signal
```

```rust
use std::sync::Arc;

use ombrac_client::OmbracClient;
use ombrac_client::config::load_from_json;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = load_from_json(
        r#"{
            "secret": "your-secret",
            "server": "your-server.example.com:443",
            "endpoint": { "socks": "127.0.0.1:1080" }
        }"#,
    )?;

    // Returns once the server has accepted the secret, or after 10 seconds if it
    // can't be reached. The client then keeps trying.
    let client = OmbracClient::build(Arc::new(config)).await?;

    tokio::signal::ctrl_c().await?;
    println!("{:?}", client.metrics().snapshot());
    client.shutdown().await;
    Ok(())
}
```

The client runs on a thread of its own and works with any Tokio runtime. `build` fails if the server turns the client away, or if no endpoint can open its port. If only one of two endpoints can't, `build` succeeds all the same, and the reason is only in the log.

| Feature | |
|---------|-|
| `endpoint-socks`, `endpoint-http` | The endpoints. Neither is on by default, and without one there is nothing to start and `build` fails |
| `datagram` | UDP |
| `tracing` | Logs with the `tracing` crate, on by default. Install a subscriber to see them, as `logging` in the configuration is not used here |

`ombrac-server` has the same structure, with `OmbracServer` in place of `OmbracClient`.

The API reference is on docs.rs, for the [client](https://docs.rs/ombrac-client) and the [server](https://docs.rs/ombrac-server). Before version 1.0 it can change with every minor version.
