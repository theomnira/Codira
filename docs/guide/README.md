# Building the Codira guide

Run `mdbook build docs/guide` from the repository root using mdBook 0.4.52.
Open `docs/guide/book/index.html` to read the generated site.

For Cloudflare Pages, use the repository root, the build command
`bash docs/guide/build-pages.sh`, and the output directory `docs/guide/book`.
The script downloads and verifies the pinned Linux x86-64 mdBook binary.
The site uses the built-in theme and search. Edit Markdown under `src/` and
list new chapters in `src/SUMMARY.md`.
