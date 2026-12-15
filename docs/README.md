# Documentation

User documentation for Hafen, built with [Astro Starlight](https://starlight.astro.build)
(PLAN.md, chapter 7.5). Developer documentation is in `CONTRIBUTING.md` and `rfcs/`.

## Working on the docs

Requires Node.js (version in `.nvmrc`; with nvm or fnm: `nvm use` / `fnm use`) and npm.

```sh
cd docs
npm ci            # install the exact versions from package-lock.json
npm run dev       # local preview on http://localhost:4321
npm test          # check the compatibility dashboard's counts and trend selection
npm run build     # run the tests and build the static site in docs/dist/
```

Pages are Markdown or MDX files in `src/content/docs/`. Add a new page to the `sidebar` in
`astro.config.mjs`. Describe only what exists; mark plans as plans, and do not cite competitor
figures unless they are sourced in `bench/sources.md`.

## CI and deployment

- The `Docs` job in `.github/workflows/ci.yml` builds the site on every pull request.
- `.github/workflows/docs.yml` deploys `main` to GitHub Pages.

Dependencies are pinned exactly (`.npmrc` sets `save-exact`); Dependabot proposes updates.

## Dependency licenses

Most npm dependencies are MIT, ISC, BSD or Apache-2.0. A few build-time packages use other
licenses: `lightningcss` (MPL-2.0), `lru-cache`, `sax` and `common-ancestor-path`
(BlueOak-1.0.0), and the optional `@img/sharp-libvips-*` binaries of `sharp` (LGPL-3.0, unused
because the site uses no image processing). They are accepted because they only run while
building the site and are never shipped with Hafen.
