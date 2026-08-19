// One source tree, one build, one Cockpit package per backend.
//
// Only the *output* is split, so shared code in libs/ stays an ordinary import and one typecheck covers
// everything. Packages go to $XDG_DATA_HOME/cockpit, which Cockpit deliberately does not cache — so a
// rebuild is visible on the next page load, with no restart and no root.

import { mkdir, readdir, copyFile } from "node:fs/promises";
import { dirname, join } from "node:path";

const home = process.env.HOME!;
const outRoot = join(process.env.XDG_DATA_HOME ?? join(home, ".local/share"), "cockpit");
const here = dirname(Bun.fileURLToPath(import.meta.url));

// Every directory with a manifest.json is a package.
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
        // Readable output: these pages are small, and a stack trace that names a real line is worth
        // more here than a few saved kilobytes.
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
