# Aero field guide

Static documentation for AeroGrid and AeroCast. Fumadocs Core resolves pages from `content/`. The same Markdown produces the HTML, local search data, per-guide `.md` files, `llms.txt` and `llms-full.txt`.

Use Node.js 22 or newer and npm. Run `npm ci` here, then `npm test` to build and check the exports, links and anchors. `npm start` builds and previews `dist/` at http://localhost:4173 using Python 3. Rebuild after edits.

For deployment, set `SITE_URL` to the site's public origin before `npm run build` to generate canonical links, an XML sitemap and absolute links in Markdown. Serve `dist/` at the domain root with directory indexes, HTTPS for clipboard access and UTF-8 for `.md` and `.txt` files. No runtime server application or API key is needed.

To add a guide, write a trusted Markdown file under `content/<product>/` with a top-level title, a blank line, and a plain introductory paragraph. Add its filename stem to that product’s ordered `topics` in `build.mjs`. The Markdown renderer allows raw HTML. Review changes before publishing.

Check AeroGrid instructions against its README, INSTALL.md and default configuration. Check AeroCast against its README and `docs/` guides. Keep preview instructions distinct from published releases.
