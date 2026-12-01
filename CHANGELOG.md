# Changelog

Notable changes to Eefi Browser are documented here. This changelog follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and
[Semantic Versioning](https://semver.org/).

## [0.1.5] - 2026-12-01

### Performance

- Prune blocked-host counters and stale navigation generations every sleep
  monitor tick.
- Load the Library UI on demand when opening a manager view.
- Apply active webview position and size together with one bounds update during
  resize.
- Combine ad-block, Oneko, and bookmark toolbar status into one IPC call per
  navigation.
- Use tab mutation responses to update browser state without redundant
  `list_tabs` IPC calls.

### Fixed

- Await UI-thread download-control results asynchronously instead of blocking
  Tokio workers on synchronous channels.
- Ignore stale tab-selection responses so rapid clicks keep the browser chrome
  aligned with the latest selection.
- Keep tab state intact when closing its webview fails.
- Serialize tab closing with the sleep monitor to prevent closing a tab while
  it is being discarded.
- Roll back failed Oneko settings saves so the shared SQLite connection does
  not remain in an open transaction.
- Match cosmetic document-start scripts against HTTPS URLs after HTTPS-only
  upgrades, including frame navigations.
- Load privacy preferences before creating the initial page so HTTPS-only and
  third-party-cookie protections apply to its first navigation.
- Log and default corrupt ad-block enabled and custom-list settings instead of
  blocking ad-block preference commands.
- Default corrupt privacy boolean settings to disabled and log the invalid
  setting so they do not block privacy commands or clear-on-exit.
- Cancel pending omnibox suggestion work when the browser component is
  destroyed.
- Restore the previously saved download directory when changing it fails.
- Make Ctrl+F5 bypass the WebView2 cache while F5 remains a regular reload.
- Track loading state per tab so switching tabs preserves the spinner and Stop
  action for in-progress navigation.
- Refresh per-site ad-block and Oneko toolbar state after SPA URL changes.
- Handle bookmark-bar refresh errors to avoid unhandled rejections.
- Prevent older message timers from clearing newer notifications.
- Clear the tab drag source when dragging ends to prevent stale tab reordering.
- Clear the custom-filter saving status when a save fails.
- Separate the bookmark list folder filter from the editor's folder selection,
  so editing does not change the active list filter.
- Debounce library bookmark/history searches and ignore stale query responses.
- Keep navigation results from background tabs from overwriting the active
  tab's address bar.
- Treat download pause-state tracking as best-effort after the native control
  action succeeds.
- Reject oversized history URLs before attempting to persist them.
- Require downloads to be complete before opening or revealing their files.
- Skip invalid persisted user-script rows so one bad entry does not block the
  script listing or page injection.
- Sweep stale updater helper and staged executable files at launch, while
  preserving the current staged update and unrelated files.
- Give each staged update executable a unique nonce so concurrent installs
  cannot collide or remove one another's in-progress downloads.
- Remove the fixed five-minute total timeout for update downloads so large
  release assets can complete on slower connections; retain the connection
  timeout and strict size and digest validation.
- Avoid guessing which download finished when multiple active records share a
  URL; URL-only completion now updates a record only when the match is unique.
- Serialize SQLite schema migrations with an immediate write transaction and
  tolerate already-created first-run objects when multiple app instances open
  the same new profile.
- Sweep crash-orphaned ad-block cache temp files and corrupt-cache quarantine
  files at startup to prevent them accumulating indefinitely.
- Treat cache files with future modification times as stale so clock skew does
  not suppress ad-block filter refreshes.
- Skip malformed procedural cosmetic rules individually so they do not prevent
  other hide rules, supported cosmetic actions, or scriptlets from being
  included in the page script.
- Cap per-host blocked-request counters in each ad-block shard, evicting an
  existing entry when the shard reaches capacity to bound long-running memory
  use.
- Retry ad-block filter-refresh startup when custom configuration cannot be read
  or the HTTP client cannot be constructed, instead of permanently stopping
  background filter updates.
- Preserve custom ad-block filter configuration saves that race with startup
  preference restoration instead of replacing them with stale database values.
- Keep HTTPS-only mode from upgrading localhost, loopback, link-local, and
  private-network hosts so local development servers and live-verification
  fixtures continue to use HTTP.
- Merge persisted site-permission grants with changes made while permissions are
  loading, preserving unrelated grants instead of discarding all persisted data.
- Remove navigation-generation tracking entries when tabs are closed to prevent
  per-window state from growing over repeated tab lifecycles.
- Continue restoring saved tabs when one tab has an invalid URL or cannot be
  recreated; log the failed tab and preserve the successfully restored tabs and
  active selection.
- Bound the complete browser exit cleanup, including session flushing, privacy
  preference loading, and profile-data clearing, with a five-second timeout so
  a stalled cleanup cannot prevent the browser from exiting.

## [0.1.4] - 2026-11-28

### Added

- Add best-effort built-in filters for known YouTube ad requests, player ad
  metadata, and overlays, plus Twitch ad hosts and paths. These rules are
  available before downloaded filter lists finish updating.

### Changed

- Reuse the profile's SQLite connection and add indexed substring search for
  omnibox history suggestions; cap bookmark suggestions and combine them into
  one request.
- Parallelize independent browser startup reads and coalesce redundant page
  webview resize updates.
- Reduce lock hold time when recording blocked-request counts.
- Coalesce session persistence during bursts of page and title events, and
  flush pending session changes on graceful application exit.
- Refresh toolbar status once per completed page navigation.
- Fetch built-in and custom ad-block lists concurrently with a bounded worker
  count.

### Fixed

- Ignore stale bookmark/ad-block status responses and serialize tab activation
  with sleeping-tab transitions.
- Invalidate the compiled ad-block engine when built-in rules change, so
  existing profiles rebuild stale cached rules after restart.
- Reject invalid filter-list responses without replacing the last-known-good
  cache, recover corrupted custom-list caches, and retry failed updates sooner.
- Apply adblock engine URL rewrites and available redirect resources to
  intercepted WebView2 requests.

### Removed

- Remove the password manager UI, DPAPI vault commands, and page form
  integration. Existing encrypted credential records in older profiles are
  preserved and are no longer accessible from the browser.

### Known limitations

- Ads stitched into the same media stream as the video may not be reliably
  blocked.

## [0.1.3] - 2026-11-28

### Added

- Added Reader Mode for web articles, with adjustable text size and column
  width, light/sepia/dark themes, and an in-page exit control.
- Added live download byte progress with pause, resume, and cancel controls.
- Added a persistent **Ask where to save each file** preference. Choosing a
  location opens the Windows save dialog before the download starts.

### Fixed

- Keep active downloads in the list when clearing completed download records.
- Remove a canceled download's partial file after WebView2 finishes canceling it.

## [0.1.3-beta] - 2026-11-27

### Added

- Added **Reopen closed tab** to the Browser menu and the `Ctrl+Shift+T`
  shortcut. Recently closed tabs are kept per window for the current session,
  including their URL, title, and tab group.

### Fixed

- Track single-page route changes through WebView2's native history event so
  the full URL is retained in the address bar and when reopening a closed tab.
  Hover or focus the address bar to read long URLs in a wrapped preview.

## [0.1.2] - 2026-11-27

### Added

- Added a local Home page for new and blank tabs, with a search box and
  shortcuts to bookmarks on the bookmarks bar. The Home button now opens this
  page instead of navigating to Google.
- Added automated version-format tests to CI for stable versions and arbitrary
  valid SemVer prerelease labels.

### Changed

- `VERSION` now synchronizes valid SemVer prerelease labels such as `alpha`,
  `beta`, or custom labels without requiring a specific channel name. Keep the
  `v` prefix for Git release tags only; do not put it in `VERSION`.
- Keep SQLite's schema marker at version 6 for compatibility with older browser
  builds. Future database changes must remain additive and must not advance the
  marker.
- Updated the SHA-256 dependency and updater digest encoding to keep integrity
  verification compatible with `sha2` 0.11.

### Fixed

- Databases previously marked as schema version 7 are reopened with the
  compatible version-6 marker. Existing site settings remain intact.

## [0.1.2-oneko] - 2026-11-26

### Added

- Added the optional Oneko cat overlay with a toolbar toggle, `Ctrl+Shift+K`
  shortcut, per-site hiding, speed/size settings, and reduced-motion support.
- Added Rust backend integration tests for navigation/storage workflows,
  download recovery, session persistence, and legacy database migration.
- Added a security policy with private vulnerability-reporting guidance.

## [0.1.1] - 2026-11-26

### Added

- Added an updater settings section with stable and beta release channels,
  optional automatic installation, startup checks, and a manual update check.
- Added release executable assets and GitHub pre-release tagging so the
  portable browser can download and install updates from GitHub Releases.
- Added the WebView2 print dialog. Use **Print** from the browser menu or press
  `Ctrl+P` while the browser chrome or a page is focused.
- Added **Save as PDF** from the browser menu. Choose a destination with the
  native save dialog; WebView2 writes the active page directly to a PDF and
  includes page backgrounds.

### Changed

- The open browser menu now uses a scrollable panel on the right, and the page
  webview resizes into the remaining space instead of being hidden behind the
  menu.

### Fixed

- Prevented printing or PDF export from stale/sleeping tabs; wake a sleeping
  tab before printing or exporting it.
- Validate the selected PDF destination and ensure the saved file uses the
  `.pdf` extension.

## [0.1.0] - 2026-11-26

The first public, early-development release of Eefi Browser for Windows.

### Added

- Added a Tauri 2 desktop shell with a Rust backend, Svelte/TypeScript browser
  interface, and Microsoft Edge WebView2 for rendering pages.
- Added an address bar that accepts web addresses or search queries, plus
  back, forward, reload, stop, home, and common keyboard shortcuts.
- Added native page tabs with drag reordering, separate browser windows,
  named/color tab groups, and main-window session restoration.
- Added configurable tab sleeping. Sleeping releases an inactive page webview;
  returning to the tab reloads its current address.
- Added SQLite-backed bookmarks and folders, searchable browsing history,
  download records, browser settings, and saved session state.
- Added bookmark-bar support, Netscape HTML bookmark import/export, history
  deletion, and controls for clearing history, cookies, and disk cache.
- Added a native WebView2 request blocker with built-in filter sources,
  per-site allowlisting, custom HTTPS filter lists/rules, and a bounded set of
  cosmetic filters.
- Added private windows, optional HTTPS-only upgrades, per-site permission
  controls, Do Not Track / Global Privacy Control request headers, and initial
  cookie controls.
- Added a Windows DPAPI-protected password vault for manually saving, viewing,
  and deleting credentials.
- Added user scripts with host/path matching, WebView2 DevTools, and
  find-in-page with previous/next match navigation.
- Added Windows CI and portable ZIP release workflows, plus issue and pull
  request templates.

### Known limitations

- This is an unsigned early-development build and may display a Windows
  SmartScreen warning. The portable ZIP requires the WebView2 Evergreen Runtime.
- Ad and tracker blocking, cosmetic filtering, and popup handling are
  incomplete and may vary across websites and WebView2 versions.
- Sleeping tabs do not retain in-page state or back/forward history.
- Downloads do not yet have byte progress, pause/resume/cancel controls, or an
  “ask where to save” prompt. Bookmark HTML import/export does not preserve
  nested folders, and only the main window is restored at startup.
- Third-party cookie control strips cookies from cross-site requests but does
  not prevent WebView2 from storing cookies received in responses. Private
  browsing does not make network activity anonymous.
- The password vault does not autofill forms or manage address/payment data.
  User scripts run in the normal page context and are not isolated from page
  JavaScript.
