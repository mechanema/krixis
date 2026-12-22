# Krixis website

The website of Krixis, in Rust: one page that explains the factory, from the labelled issue to the pull request. The
same axum router runs in a Cloudflare Worker, compiled to WebAssembly, and in a local server. It is not deployed.

## Pages

| Address         | Content                                                                                       |
| --------------- | --------------------------------------------------------------------------------------------- |
| `/`             | The line of a run, how a run works, the principles, the architecture, the MVP and the roadmap |
| any other path  | The 404 page, with status 404 and `Cache-Control: no-store`                                   |
| `/style.css`    | The style sheet of every page                                                                 |
| `/favicon.svg`  | The mark on a dark tile, `assets/logo/favicon.svg`                                            |
| `/fonts/{file}` | The font of the site, `archivo-2.001-latin.woff2`                                             |

## Content

Every fact on the home page comes from the documentation of this repository:

- the run states, their order and the gate outcomes: [specification](../../docs/specification.md), section 6;
- the principles: [specification](../../docs/specification.md), section 2;
- the architecture flow: [specification](../../docs/specification.md), sections 4 and 9, and
  [architecture](../../docs/explanation/architecture.md);
- the MVP scope and the four phases: [roadmap](../../docs/roadmap.md).

The comment at the top of `templates/index.html` maps each section to its source. When one of these documents changes,
update `templates/index.html` in the same pull request.

## Design

The design direction is "The line": the run is drawn as a production line on a concrete floor. Gates are arches, which
pass the work or stop it, and the logo is one of them; agents are cubes, where a model writes. The last cube closes its
lid once on load, and stays still with `prefers-reduced-motion`.

- **Colors.** The logo colors: the graphite `#2B2F38` of the gate, the slate `#5B6270` of the belt and the amber
  `#FFB547` of the lamp, on a concrete ground `#E4E6E9`. `static/style.css` holds them as custom properties.
- **Logo.** The header draws the gate of `assets/logo/mark.svg` with classes: the gate takes the text color, so it
  reads in both themes.
- **Dark theme.** It follows `prefers-color-scheme`. The site has no script, so there is no theme switch.
- **Type.** Archivo alone: width 125 and weight 800 for display, width 100 for text. Code uses the system monospace
  font. The font is self-hosted: see [fonts/README.md](fonts/README.md).

## Security

`src/security.rs` sets the same headers on every answer, the 404 page included: a Content-Security-Policy that allows
no script and no inline style, `X-Content-Type-Options`, `Referrer-Policy`, `Strict-Transport-Security`,
`Permissions-Policy` and `X-Frame-Options`. The pages therefore hold no `<script>`, no `<style>` and no `style`
attribute: the tests of `src/router_tests.rs` check it.

## Layout

```text
crates/krixis-website/
├── Cargo.toml
├── wrangler.jsonc        # the Worker: no workers.dev URL, no preview URLs, no routes, no binding
├── fonts/                # Archivo, its license and how the file was built
├── static/style.css      # tokens, fonts and layout
├── templates/            # askama: base.html, index.html, not_found.html, cube.html
└── src/
    ├── lib.rs            # the router and the cache headers
    ├── pages.rs          # the pages
    ├── assets.rs         # the style sheet, the favicon and the font
    ├── security.rs       # the security headers and the Content-Security-Policy
    ├── worker.rs         # the `fetch` entry point of the Worker, which converts its requests and answers (wasm32 only)
    ├── main.rs           # the local server
    └── router_tests.rs   # the routes, asked without a socket
```

## Development

From the root of the repository:

```bash
make website-run   # the local server, http://127.0.0.1:4321
make website-dev   # the Worker under wrangler dev, http://localhost:8787
cargo test --package krixis-website
```

`make website-dev` runs the pinned wrangler with `npx`, so it needs Node.js. It builds the Worker with the
`build.command` of `wrangler.jsonc` (`worker-build` 0.9.0, `--release`), which needs the `wasm32-unknown-unknown`
target: `rustup target add wasm32-unknown-unknown`.

## Deployment

Not deployed. `wrangler.jsonc` sets `workers_dev: false` and `preview_urls: false`, and declares no routes and no
custom domain, so no public URL exists. The pages carry no canonical URL. Set them when the website gets a hostname.
