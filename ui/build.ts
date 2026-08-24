// One source tree, one build, split into per-backend Cockpit packages only in the output. Because
// `libs/` is bundled rather than pre-split, it stays a plain import and one typecheck covers every
// backend. Packages go to `$XDG_DATA_HOME/cockpit`, which Cockpit does not cache, so a rebuild shows on
// the next page load.

import { mkdir, readdir, copyFile } from "node:fs/promises";
import { dirname, join } from "node:path";

const home = process.env.HOME!;
const outRoot = join(process.env.XDG_DATA_HOME ?? join(home, ".local/share"), "cockpit");
const here = dirname(Bun.fileURLToPath(import.meta.url));

// A package is any directory with a manifest.json, in `ui/` for a backend and in `ui/examples/` for
// one of the two backends that exist to be copied. Names on the command line pick some of them, which
// is how `cargo xtask install imap` builds the one page it installs. With no names, every page under
// `ui/` and none of the examples, which matches what `cargo xtask install` installs.
const pages = new Map<string, string>();
const examples: string[] = [];
for (const root of [here, join(here, "examples")]) {
    for (const entry of await readdir(root, { withFileTypes: true })) {
        if (!entry.isDirectory() || entry.name === "libs" || entry.name === "node_modules") continue;
        if (entry.name === "examples") continue;
        if (!(await Bun.file(join(root, entry.name, "manifest.json")).exists())) continue;
        pages.set(entry.name, join(root, entry.name));
        if (root !== here) examples.push(entry.name);
    }
}
const backends = [...pages.keys()].filter((name) => !examples.includes(name));
const wanted = process.argv.slice(2);
for (const name of wanted) {
    if (!pages.has(name)) {
        console.error(`${name}: no such page here`);
        process.exit(1);
    }
}
const chosen = wanted.length ? wanted : backends;

for (const backend of chosen) {
    const from = pages.get(backend)!;
    const out = join(outRoot, backend);
    await mkdir(out, { recursive: true });

    const built = await Bun.build({
        entrypoints: [join(from, "main.ts")],
        outdir: out,
        target: "browser",
        // Readable on purpose: the pages are small, and a stack trace that names the exact line beats a
        // few saved kilobytes.
        minify: false,
    });
    if (!built.success) {
        console.error(`${backend}: build failed`);
        for (const log of built.logs) console.error(log);
        process.exit(1);
    }

    for (const file of ["index.html", "manifest.json"]) {
        await copyFile(join(from, file), join(out, file));
    }
    await copyFile(join(here, "libs/style.css"), join(out, "style.css"));
    console.log(`${backend} -> ${out}`);
}
