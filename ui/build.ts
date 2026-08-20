// One source tree, one typecheck, one build; the split into per-backend Cockpit packages happens only
// in the output. Because libs/ is bundled rather than pre-split, its code stays a plain import and a
// single typecheck covers every backend. Packages land in $XDG_DATA_HOME/cockpit, a directory Cockpit
// deliberately does not cache, so a rebuild is visible on the next page load - no restart, no root.

import { mkdir, readdir, copyFile } from "node:fs/promises";
import { dirname, join } from "node:path";

const home = process.env.HOME!;
const outRoot = join(process.env.XDG_DATA_HOME ?? join(home, ".local/share"), "cockpit");
const here = dirname(Bun.fileURLToPath(import.meta.url));

// A package is simply any directory here that carries a manifest.json.
const backends: string[] = [];
for (const entry of await readdir(here, { withFileTypes: true })) {
    if (!entry.isDirectory() || entry.name === "libs" || entry.name === "node_modules") continue;
    if (await Bun.file(join(here, entry.name, "manifest.json")).exists()) backends.push(entry.name);
}

for (const backend of backends) {
    const out = join(outRoot, backend);
    await mkdir(out, { recursive: true });

    const built = await Bun.build({
        entrypoints: [join(here, backend, "main.ts")],
        outdir: out,
        target: "browser",
        // Deliberately readable: the pages are too small for size to matter, and a stack trace that
        // identifies the exact line beats a few saved kilobytes.
        minify: false,
    });
    if (!built.success) {
        console.error(`${backend}: build failed`);
        for (const log of built.logs) console.error(log);
        process.exit(1);
    }

    for (const file of ["index.html", "manifest.json"]) {
        await copyFile(join(here, backend, file), join(out, file));
    }
    await copyFile(join(here, "libs/style.css"), join(out, "style.css"));
    console.log(`${backend} -> ${out}`);
}
