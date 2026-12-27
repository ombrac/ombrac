# Embedding

The client can be part of another program, either through its C interface or as a Rust crate. Both take the same [configuration](./configuration.md#client) as the program.

- [C interface](#c-interface)
- [iOS and macOS](#ios-and-macos)
- [TUN device](#tun-device)
- [Rust](#rust)

## C interface

```bash
cargo build --release -p ombrac-client --features ffi
```

This creates a static library `libombrac_client.a` and a shared one in `target/release/`. The header is [`ombrac_client.h`](../crates/ombrac-client/ombrac_client.h).

| Function | |
|----------|-|
| `ombrac_client_set_log_callback` | Sets where the log goes. Call it first, as errors are only reported there |
| `ombrac_client_service_startup` | Takes the configuration as JSON, connects, and starts the endpoints. Returns `0`, or `-1` on failure |
| `ombrac_client_service_rebind` | Tells the client that the network has changed, for example from Wi-Fi to mobile. It then connects again without a delay |
| `ombrac_client_service_shutdown` | Closes the connection and stops everything. The client can be started again afterwards |
| `ombrac_client_get_version` | The version. The string belongs to the library |

```c
#include <stdio.h>
#include <unistd.h>
#include "ombrac_client.h"

/* Called on a thread of the library. `buf` has no terminating zero, and is only
 * valid until this returns. */
static void on_log(const char *buf, uintptr_t len) {
    fprintf(stderr, "%.*s\n", (int)len, buf);
}

int main(void) {
    LogCallback callback = on_log;
    ombrac_client_set_log_callback(&callback);

    const char *config =
        "{"
        "  \"secret\": \"your-secret\","
        "  \"server\": \"your-server.example.com:443\","
        "  \"endpoint\": { \"socks\": \"127.0.0.1:1080\" }"
        "}";
    if (ombrac_client_service_startup(config) != 0) {
        return 1; /* The reason is in the log. */
    }

    pause(); /* The client runs on threads of its own. */

    ombrac_client_service_shutdown();
    return 0;
}
```

On Linux:

```bash
cc main.c -I crates/ombrac-client target/release/libombrac_client.a -lpthread -ldl -lm -o example
```

Mind the following:

- `startup` waits until the server has answered, for up to 10 seconds. Don't call it on the thread of the user interface.
- `startup` also returns `0` if an endpoint could not start, for example because its port is in use. That is only in the log.
- A process has one client at most. Call the functions one after the other, not at the same time.

The server has the same interface with the prefix `ombrac_server_`, without `rebind`. Its header is [`ombrac_server.h`](../crates/ombrac-server/ombrac_server.h).

## iOS and macOS

On a Mac with Xcode, this builds an XCFramework for iOS, the iOS simulator and macOS:

```bash
./scripts/build_xcframework_ombrac_client.sh
```

Add `target/xcframework/OmbracClient.xcframework` to your project, and call the functions above after `import OmbracClient`.

Network extensions on iOS may only use little memory, so the [flow-control windows](./configuration.md#flow-control-windows) are smaller there by default.

## TUN device

On iOS and Android only the system can create the device. Pass its file descriptor as `tun_fd`:

```json
{
  "secret": "your-secret",
  "server": "your-server.example.com:443",
  "endpoint": {
    "tun": { "tun_fd": 42 }
  }
}
```

Your application sets the addresses, the MTU, the routes and the DNS server of the device, and `tun_ipv4`, `tun_ipv6` and `tun_mtu` are ignored. What [TUN Device](./tun.md#how-it-behaves) says about DNS and private addresses applies here as well.

## Rust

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

    // Returns once the server has accepted the secret.
    let client = OmbracClient::build(Arc::new(config)).await?;

    tokio::signal::ctrl_c().await?;
    println!("{:?}", client.metrics().snapshot());
    client.shutdown().await;
    Ok(())
}
```

The client runs on threads of its own and works with any Tokio runtime. If the features include no endpoint, there is nothing to start and `build` fails.

| Feature | |
|---------|-|
| `endpoint-socks`, `endpoint-http`, `endpoint-tun` | The endpoints. None of them is on by default |
| `datagram` | UDP |
| `tracing` | Logs with the `tracing` crate, on by default. Install a subscriber to see them, as `logging` in the configuration is not used here |

The API reference is on [docs.rs](https://docs.rs/ombrac-client). Before version 1.0 it can change with every minor version.
