# Website

The product site for Commerce Orchestrator, meant for <https://commerce.icegaming.org>. It is static, with no build step, no dependencies and no third-party requests. The guides stay on the [docs site](https://ancientice.github.io/commerce-orchestrator-api/).

| Path | What it is |
|------|------------|
| `public/` | Everything that is served |
| `public/_headers` | Cloudflare Pages headers, including a Content Security Policy that blocks inline styles and scripts |
| `scripts/check_site.py` | Checks links, anchors, SEO tags, CSP rules, and that the release and protocol versions match `Cargo.toml` and the main README |

## Run it locally

```sh
python -m http.server 8098 --bind 127.0.0.1 --directory website/public
python website/scripts/check_site.py
```

The receipts in the hero show what the server returns for the demo catalog in [getting started](../docs/getting-started.md). If checkout behaviour or error codes change, update them.

## Deploy

`.github/workflows/website.yml` checks the site on pull requests and deploys `public/` on every push to `main` that touches it. Set these once under Settings > Secrets and variables > Actions:

- Secret `CLOUDFLARE_API_TOKEN`, with the **Cloudflare Pages: Edit** permission
- Secret `CLOUDFLARE_ACCOUNT_ID`
- Variable `CLOUDFLARE_PAGES_PROJECT`, the name of an existing Pages project

Then attach the domain to that project under Custom domains. Without all three settings the workflow runs the checks and skips the deploy.

To use another domain, replace `commerce.icegaming.org` in `public/` and in `scripts/check_site.py`.
