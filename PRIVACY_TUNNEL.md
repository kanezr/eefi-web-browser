# Privacy Tunnel: architecture and staged roadmap

## Current implementation status

The current increment starts a loopback-only HTTP proxy with a random
per-process credential, uses it for all page WebViews, attaches WebView2's
Basic Authentication callback, and routes requests through the currently
selected backend (currently direct/off only). The proxy supports HTTP and
CONNECT and has local tests for authentication and stream forwarding. It also
contains a bounded WireGuard configuration parser, AllowedIPs routing policy,
and a tested BoringTun peer engine with a connected UDP handshake/datagram
transport. A bounded smoltcp IP device adapter and userspace IP/TCP stack now
configure interface addresses and routes, select peers by AllowedIPs, and
create TCP sockets whose emitted packets are checked against AllowedIPs and
encrypted through the matching peer's UDP transport. The async UDP packet pump
is tested bidirectionally against an in-process WireGuard peer, and a one-shot
smoltcp/WireGuard exchange completes a TCP handshake. A long-running session
driver and the proxy TCP stream bridge are not implemented.
The current UDP transport resolves the configured peer endpoint through the
OS resolver before its handshake when that endpoint is a hostname;
browser-page DNS is not yet routed through this transport.

The long-running BoringTun-to-smoltcp session driver and proxy integration for
WireGuard, Tor, kill switch, profile persistence, tunnel UI, and live WebView2
proxy-authentication verification are **not implemented**.
The design descriptions below are the intended behavior, not claims that those
protections are already active.

## Architecture

The tunnel is a browser-owned outbound client, never a server or relay. A
Rust-managed HTTP forward proxy binds only to `127.0.0.1` on an OS-assigned
port. It requires a fresh random Basic-auth credential for each app process.
WebView2 receives the proxy address at WebView creation, and its
`BasicAuthenticationRequested` callback supplies the credential only for the
proxy's private challenge. The proxy has no listener on LAN interfaces and
rejects unauthenticated requests. Browser chrome continues to load the local
app origin; its app assets do not traverse the proxy.

The proxy owns the sole active `TunnelBackend`. Its `dial` operation is the
only way an authenticated proxy request can open an upstream stream. Off mode
uses ordinary outbound TCP; WireGuard uses BoringTun packets carried over one
UDP peer socket and a smoltcp userspace IP interface; Tor uses Arti's async
TCP streams. A missing, connecting, or failed tunnel never silently falls back
to direct traffic when the kill switch is enabled. No OS routes, adapters,
drivers, or global proxy settings are changed.

WebView proxy configuration is fixed at creation time. The listener therefore
starts before any WebView and stays present for the app lifetime; changing mode
changes the proxy's backend rather than changing the system proxy. All
WebViews use the same proxy URL and browser arguments, and each gets the auth
callback. This keeps WebView2's user-data-folder environment options
consistent while tabs continue sharing their existing profile. Unsupported
WebView2 runtimes must fail closed rather than create a direct-connected page.

## Crate choices

- `boringtun`: client-side WireGuard protocol state machine; not a complete
  userspace network stack by itself.
- `smoltcp`: userspace IP/TCP/UDP sockets. The project must provide and test
  the packet device and WireGuard UDP pump; using these crates does not itself
  make a working VPN.
- `arti-client`: official Rust Tor client providing async streams and
  per-client/per-stream circuit isolation. Initialize it only when Tor is
  selected. Its data and consensus state are kept in the app profile.
- Existing `tokio`: async loopback listener, stream forwarding, and tunnel
  workers. Windows DPAPI protects imported WireGuard private keys; profile
  metadata and tunnel preferences use the existing SQLite settings store.
- Tauri 2.12.7 / Wry 0.57.3: `WebviewBuilder::proxy_url` accepts HTTP or SOCKS5
  URLs. On Windows Wry maps it to WebView2's `--proxy-server`. Wry's proxy
  endpoint carries only host and port, so the local proxy uses HTTP Basic
  challenge authentication and WebView2's `ICoreWebView2_10` event rather
  than embedding credentials in `proxy_url`.

## Files and modules

- Add `src-tauri/src/tunnel/{mod.rs,proxy.rs,backend.rs,wireguard.rs,tor.rs}`.
- Add `src-tauri/src/tunnel/wireguard_config.rs` and focused tests for parsing,
  validation, routing, and kill-switch behavior.
- Extend `src-tauri/src/storage/` with additive settings/profile operations;
  do not delete legacy profile data or store private keys in plaintext.
- Integrate proxy setup and authentication in `src-tauri/src/lib.rs` and
  `src-tauri/src/tabs/mod.rs`; update Tauri command ACLs and generated schemas.
- Add tunnel commands/events and UI in `src/App.svelte` and
  `src/Library.svelte`; update `README.md`, `ARCHITECTURE.md`, and
  `CHANGELOG.md`.

## Stages and acceptance checks

### A — Local proxy and WireGuard backend

Parse/import WireGuard configuration without logging secrets, protect keys
with DPAPI, bind/authenticate the loopback proxy, implement the BoringTun +
smoltcp packet and stream path, and route page webviews through it. Test
configuration validation, proxy authentication/bind address, routing decisions,
and blocked traffic when the backend is unavailable. Test an actual connection
only with a user-supplied provider profile; the project includes no endpoint,
key, or provider configuration.

### B — UI, profiles, and settings

Add profile import/edit/rename/delete, last-used connect, connection state,
settings persistence, toolbar/menu controls, and `tunnel-state-changed`.
Validate with frontend checks/build and backend profile-store tests; manually
import a user-owned profile and confirm/reject it.

### C — Tor backend

Add optional `arti-client` support, on-demand bootstrap progress, circuit
rotation, and site/tab isolation where Arti supports it. Test with Arti's
documented test facilities and manually verify a proxied exit IP. Explain that
WebView2 is not Tor Browser and has a different fingerprint.

### D — Kill switch and leak protections

Fail closed on tunnel loss; force HTTPS-only while connected; block unsupported
UDP/IPv6 paths and deny sensitive permissions; test leak-check requests through
the active backend. Verify WebRTC behavior with the installed WebView2 runtime,
not just unit tests.

### E — Stats, reconnect, bypass, and polish

Add byte counters, handshake/health monitoring, bounded exponential reconnect,
sleep/wake handling, explicit bypass policies, settings/help, and keyboard
shortcut. Test each routing/bypass combination and manually test network
changes. Bypass is explicit direct routing and must be clearly shown to users.

## Testing this increment

Run the backend tests and frontend check from the repository root:

```powershell
cargo test --manifest-path src-tauri\Cargo.toml tunnel::
npm run check
```

For a Windows runtime smoke test, install WebView2 Runtime 1.0.1150.38 or
newer, run `npm run tauri dev`, and load both an HTTP and an HTTPS page. The
proxy's local bind, authentication rejection, CONNECT forwarding, and HTTP
request rewriting are covered by unit tests. The WebView2 authentication
callback has not yet been live-tested in this environment.

This increment does not complete Stage A: it has no WireGuard packet
transport, no tunnel-mode UI, and no kill switch. Do not use it to claim
WireGuard, Tor, or leak protection.

## Known platform and security limits

- `proxy_url` is a builder setting and does not reconfigure already-created
  webviews. Keeping all WebViews on one long-lived local proxy avoids rebuilds;
  the proxy must be initialized before any WebView can load. Wry requires
  WebViews with different browser arguments to use different data directories,
  so chrome and page webviews use the same proxy arguments to retain their
  shared profile.
- Tauri documents Windows support for `proxy_url`; macOS requires the
  `macos-proxy` feature and macOS 14+, while Android/iOS are unsupported.
  Linux support depends on its Wry/WebKitGTK backend. This project targets
  Windows and will not claim other platforms without runtime tests.
- WebRTC, UDP, IPv6, DNS, browser updates, and filter-list networking are
  separate leak surfaces. They are not protected merely because HTTP(S) uses
  a proxy; each requires explicit routing/blocking and runtime verification.
- Tor mode cannot provide Tor Browser's anti-fingerprinting protections.
  Streaming and large downloads may be slow or refused by sites.
- The feature is not complete until each stage passes its tests and the
  Windows WebView2 live checks. No tunnel provider, endpoint, or credentials
  are bundled.
