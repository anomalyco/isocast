# isocast.com

The site is one static page in `website/public/` that mounts a prebuilt Rune
WebAssembly build of the Isocast desktop UI (dual WebGPU and WebGL2 fallback)
under a minimal header (Isocast, an OS-aware Download picker, and GitHub).
While the WebAssembly bundle streams in, a static preview image and a 2 px
progress bar are shown; on Data Saver or 2G connections, loading waits for a
click. No site bundler runs at deploy time: `website/public/` is served as is
from the domain root, and `website/` around it holds only the deploy config.

The committed WebAssembly bundle (`BUILD = '6da9c507'` in `boot.js`) is a
prebuilt `0.0.11` browser demo; the `wasm32` build target for `isocast-rune`
is not yet on `main`, so releases do not rebuild it automatically.

## Hosting and deployment

isocast.com is a Cloudflare Worker with static assets and no code of its own:
`isocast-site`, on the `anomaly-production` account
(`15d29c8639fd3733b1b5486a2acfd968`), serving `isocast.com` and
`www.isocast.com` (zone `isocast.com`, Always Use HTTPS). The config, in
`website/`:

- `cloudflare.config.ts`: the Worker's name, compatibility date, domains and
  observability, and how assets are served: `notFoundHandling: "404-page"`
  (a missing path gets `404.html` with status 404) and
  `htmlHandling: "auto-trailing-slash"`;
- `wrangler.config.ts`: the assets directory, `public/`;
- `package.json` and `package-lock.json`: the pinned `cf` and `wrangler`
  that package and deploy it.

Only `public/` is uploaded. `node_modules/` and the build output
`.cloudflare/` stay out of git (`website/.gitignore`) and out of the upload.

Production deploys run automatically through
`.github/workflows/deploy-website.yml` (**Deploy website**) on pushes to
`main` in `anomalyco/isocast` that touch `website/**`,
`.github/workflows/deploy-website.yml` or
`.github/release/cloudflare-token.sh`, and on manual `workflow_dispatch` from
`main` (in the `production` environment, on `ubuntu-24.04` with Node 24).
Before minting any credential, the job runs `npm ci`, `npm test` and
`npx cf deploy --dry-run`. It then assumes
`arn:aws:iam::604439173067:role/github/isocast-production` via OIDC
(`output-env-credentials: false`), mints a short-lived, step-scoped Cloudflare
token with `.github/release/cloudflare-token.sh` (no stored Cloudflare token),
runs `npx cf deploy`, and smoke-tests `/`, `/nope` (404), `/llms.txt`,
`/img/og-0.0.11.jpg` and `/app_bg.wasm` (`Content-Type: application/wasm` and
Brotli wire size).

To dry-run asset packaging locally from `website/`:

```sh
npm ci            # once, and after package-lock.json changes
npm test          # loader and recovery regression tests (Node only)
npm run check     # cf deploy --dry-run --profile work: builds, uploads nothing
```

`npm run deploy` (`cf deploy --profile work`) remains in `package.json`, but
requires write permission on `anomaly-production` (read-only accounts receive
403); use `deploy-website.yml` for production deploys.

## Files the site serves

Everything in `website/public/`:

- `index.html`, `404.html`, `llms.txt`, `robots.txt`, `sitemap.xml`,
  `site.webmanifest`, `favicon.ico` and `_headers` (response headers, which
  Cloudflare applies and doesn't serve as a file);
- `style.css`, `boot.js` (OS-aware download handler, streaming WASM progress,
  Data Saver / 2G prompt, and `BUILD` / `RAW_WASM` / `WIRE_LABEL`),
  `loader.js` (dual-GPU variant selector and WebGL2 fallback loader,
  originally copied from Rune's `scripts/web-loader.mjs`) and `recovery.js`
  (restores the static poster and visible Retry after a late GPU failure);
- `app.js` and `app_bg.wasm` (WebGPU build), `app-webgl.js` and
  `app-webgl_bg.wasm` (WebGL2 fallback build), and `snippets/`
  (`wasm-bindgen` JS helpers in hashed subdirectories);
- `img/`: `favicon.svg`, `icon-32.png`, `icon-64.png`, `icon-192.png`,
  `icon-512.png`, `apple-touch-icon.png`, `og-0.0.11.jpg` (1200×630 Open
  Graph preview), `preview-desktop.jpg` and `preview-mobile.jpg` (static
  first-frame posters);
- `media/`: `isocast-sans.woff2`, `isocast-display.woff2` and
  `MartianMono-ExtraLight.woff2` with `LICENSE-mona-sans`,
  `LICENSE-hubot-sans` and `LICENSE-martian-mono` (Mona Sans and Hubot Sans
  are renamed for their OFL Reserved Font Names); demo loops
  `cam-cream-loop.mp4` and `solstice-loop.mp4`; stills `cam-cream.jpg`,
  `screen-cad.jpg`, `screen-wave.jpg` and `solstice-3.jpg`; and `favicon.svg`.
  Do not rename files in `media/` without rebuilding the WebAssembly binaries:
  `./media/...` paths are baked into `app_bg.wasm` and `app-webgl_bg.wasm`.

## Headers, CSP and caching

`_headers` applies these headers to `/*`:

- **Content-Security-Policy:** `default-src 'none'`;
  `script-src 'self' 'wasm-unsafe-eval' https://static.cloudflareinsights.com/beacon.min.js/`
  (WebAssembly execution, never JS `eval`, plus the Cloudflare Web Analytics
  beacon); `style-src 'self' 'unsafe-inline'` (Rune injects runtime
  accessibility and cursor `<style>` nodes); `img-src 'self' blob: data:`;
  `media-src 'self' blob:`; `font-src 'self' data:`;
  `worker-src 'self' blob:`; `connect-src 'self' https://api.github.com`
  (used only when clicking Download for Mac or Windows); `manifest-src 'self'`;
  `base-uri 'none'`; `form-action 'none'`; `frame-ancestors 'none'`.
- **Other security headers:** `X-Content-Type-Options: nosniff`,
  `Referrer-Policy: strict-origin-when-cross-origin`,
  `Permissions-Policy: camera=(), microphone=(), geolocation=(), payment=(), usb=()`,
  `Cross-Origin-Opener-Policy: same-origin`, `X-Frame-Options: DENY` and
  `Strict-Transport-Security: max-age=31536000`.

Cache rules in `_headers`:

- `/`, `/index.html`, `/404.html`, `/style.css`, `/boot.js`, `/loader.js`,
  `/recovery.js` and `/llms.txt`: `public, max-age=0, must-revalidate`
  (`/llms.txt` also sets `Content-Type: text/plain; charset=utf-8`).
- `/*.wasm`, `/app.js`, `/app-webgl.js` and `/snippets/*`:
  `public, max-age=31536000, immutable`. `snippets/` uses `wasm-bindgen`
  content hashes, while `app*.js` and `*_bg.wasm` rely on `?v=<BUILD>` passed
  by `boot.js` — always bump `BUILD` (along with `RAW_WASM` and `WIRE_LABEL`)
  when replacing them, or clients can stay pinned to stale or mismatched
  files for up to a year.
- `/media/*`: `public, max-age=3600, must-revalidate` (unhashed filenames, no
  `?v=`, so not `immutable`).
- `/img/*` and `/favicon.ico`: `public, max-age=604800`.

## Preview

Serve `website/public/` locally with a static server that serves `.wasm` as
`application/wasm`. Check `_headers` and 404 handling on the deployed site
(`curl -sI https://isocast.com/nope`).

## A new release

The page has no hardcoded release version (`data-version` was removed with the
old static site). On click, `boot.js` fetches
`https://api.github.com/repos/anomalyco/isocast/releases/latest` (1.8 s
timeout, cached in memory, deduplicating in-flight clicks) and matches
`-arm64.dmg` for Mac or `-windows-x64-setup.exe` for Windows, accepting only
`https://github.com/anomalyco/isocast/releases/download/` URLs and falling
back to `https://github.com/anomalyco/isocast/releases/latest` on error or
without JavaScript. Selecting Linux opens `releases/latest` directly so
visitors can choose between the Ubuntu 24.04 and Debian 12 `.deb`s, the
`isocast-linux-*.tar.gz` tarballs and `SHA256SUMS`.

After publishing a release, verify the Download button and check the claims in
`index.html` and `llms.txt` against the release notes
([docs/releasing.md](releasing.md), "Cut a release", step 8). If you refresh
the embedded Rune WebAssembly bundle with Rune's
`scripts/web-build.sh --dual-gpu`, keep `loader.js`'s `options.selection` and
`onFallback` support intact (sync it into Rune's `scripts/web-loader.mjs`
first so `web-build.sh` does not overwrite it), bump `BUILD`, `RAW_WASM` and
`WIRE_LABEL` in `boot.js`, and update `img/preview-*.jpg` and the Open Graph
image (plus its path in `index.html` and `deploy-website.yml`).
