# Tide Report static site

`index.html` is a dependency-free dashboard. It loads `./data.json` at runtime.

## Generate data (after deployment)

```bash
cargo run -p tideseal-report -- \
  --rpc-url https://bsc-rpc.publicnode.com \
  --engine 0xENGINE \
  --out data.json
```

Copy `index.html` and `data.json` into a static host folder (Cloudflare Pages / GitHub Pages). The page runs in the browser from those two files and sets no cookies.

## Before deployment

There is no contract to read; the page shows a "No data.json yet" state. Do not publish fake numbers. `data.example.json` is a schema example only — rename only if you know the values are real on-chain reads.
