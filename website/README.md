# Website

The product site for Commerce Orchestrator, meant for <https://commerce.icegaming.org>. It is static and makes no third-party requests. Deploying needs no build step. The guides stay on the [docs site](https://ancientice.github.io/commerce-orchestrator-api/).

| Path | What it is |
|------|------------|
| `public/index.html` | All the text. Each section's `data-shot` names a camera shot |
| `public/assets/harbour.js` | The 3D harbour: models, light, weather, and `SHOTS`, which says what each section shows |
| `public/assets/three.js` | The parts of Three.js r186 the harbour uses (MIT), bundled from `src/three.js` |
| `public/assets/harbour.jpg` | The still picture shown while the scene loads, or without WebGL |
| `public/_headers` | Cloudflare Pages headers, including a Content Security Policy that blocks inline styles and scripts |
| `scripts/check_site.py` | Checks links, anchors, SEO tags, CSP rules, and that the release and protocol versions match `Cargo.toml` and the main README |

## Run it locally

```sh
python -m http.server 8098 --bind 127.0.0.1 --directory website/public
python website/scripts/check_site.py
```

With reduced motion switched on, the scene moves only when the reader scrolls.

If the harbour needs another part of Three.js, add it to `src/three.js` and bundle again, from this directory:

```sh
npm install --no-save three@0.186 esbuild
npx esbuild src/three.js --bundle --minify --format=esm --legal-comments=inline --outfile=public/assets/three.js
```

## Keep it true

The page says every standard is on its latest published version, and gives the date that was checked. When a standard publishes a new version, or the orchestrator moves to one, check them all again and update the versions, the "Not covered yet" lines (from the [conformance matrix](../docs/standards/conformance-matrix.md)) and the date. The amounts come from the demo catalog in [getting started](../docs/getting-started.md).

## Deploy

`.github/workflows/website.yml` checks the site on pull requests and deploys `public/` on every push to `main` that touches it. Set these once under Settings > Secrets and variables > Actions:

- Secret `CLOUDFLARE_API_TOKEN`, with the **Cloudflare Pages: Edit** permission
- Secret `CLOUDFLARE_ACCOUNT_ID`
- Variable `CLOUDFLARE_PAGES_PROJECT`, the name of an existing Pages project

Then attach the domain to that project under Custom domains. Without all three settings the workflow runs the checks and skips the deploy.

To use another domain, replace `commerce.icegaming.org` in `public/` and in `scripts/check_site.py`.
