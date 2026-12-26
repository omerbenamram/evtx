# Docs site

The docs for evtx, mft, pyevtx-rs and pymft-rs, built with [Fumadocs](https://fumadocs.dev) as a static site: <https://dfir.omerba.dev/docs/>.

```bash
npm ci
npm run dev     # http://localhost:3000/docs
npm run build   # static site in out/
```

Pages are MDX files in `content/docs/`; each folder's `meta.json` sets the sidebar order.

## Writing a page

The reader is an analyst with a file and a question. Write the page a colleague would want:

- Start with the situation and a command, then its output. Explain after.
- Run every command and paste what it printed. When the output is too long, cut it with a filter in the command (`jq`, `cut`, `head`), not by hand, so that the reader gets the same thing. The event log examples use `samples/` of this repository. The NTFS examples use the Narcos-1 image from Digital Corpora (`narcos-ccleaner.MFT` and the files extracted from the same volume).
- Give numbers you measured, with the size of the input, in place of words such as "fast".
- Say what goes wrong and what a result does not prove: dirty logs, reused records, a slack entry that is not a deleted file.
- A feature that is merged but not released gets a `<Callout title="Not in a release yet" type="warn">` that names the version it ships with, or says "the next release" when the number is not decided. A release of `mft`, `pymft-rs` or `pyevtx-rs` happens in another repository, so it needs a pull request here afterwards. Remove the note in the release pull request, and say once on the page which version the feature needs, where the page introduces it.

The build also writes, for agents:

- `/llms.txt`: an index of every page, linking to its markdown.
- `/llms-full.txt`: every page in one file.
- `/llms.mdx/docs/<page>/content.md`: one page as markdown.

## Where it is served

GitHub Pages serves this repository at <https://dfir.omerba.dev/>, and two sites share that address. The log viewer (`evtx-wasm/evtx-viewer`) has the front page, because links to its old address, `https://omerbenamram.github.io/evtx/`, redirect there. The docs are under `docs/`. `.github/workflows/deploy-pages.yml` builds both on a push to `master` that changes either one or `Cargo.toml`, and copies them into one folder. Every release changes `Cargo.toml`, so the viewer runs the parser of the latest release, or a newer one. So the docs have no page of their own at `/`, and the workflow fails when both sites write a file of the same name.

The domain is set in the repository's Pages settings, not in a file. It is a `CNAME` record of `dfir.omerba.dev` to `omerbenamram.github.io`. Every link of both sites starts at the root of that host, so the workflow deploys nothing while Pages serves the repository anywhere else.
