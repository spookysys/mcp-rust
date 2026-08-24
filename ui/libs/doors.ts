// What an agent is offered at each door. One card per door: the facts about the socket, the handshake,
// then one table each for `tools/list`, `resources/list`, `resources/templates/list` and
// `prompts/list`, with every field an agent would read. A tool or a prompt is one row, and each of its
// arguments is a row under it.
//
// Nothing here is written per backend. The `doors` of the status resource come from the backend's
// `const DOORS`, by the same `Door::stem` and `Door::describes` that `cargo xtask install` writes the
// units from; the page opens each door the way an agent would, lists the four kinds, and hangs up.

import { el, view } from "./dom.ts";
import { Mcp, type Schema, type Tool } from "./mcp.ts";
import { openDoor } from "./transport.ts";

/** One door as the status resource describes it. */
interface Door {
    door: string;
    socket: string;
    unit: string;
    /** The `Description=` of the socket unit, which is what `systemctl` shows for the door. */
    description: string;
}

/** The cards for every door the status names, in that order. */
export async function doorCards(backend: string, doors: Door[]): Promise<HTMLElement[]> {
    return Promise.all(doors.map((door) => doorCard(backend, door)));
}

async function doorCard(backend: string, door: Door): Promise<HTMLElement> {
    const suffix = door.door === "main" ? "" : door.door;
    const card = el(
        "section",
        { class: "card" },
        el("h2", {}, `door: ${door.door}`),
        view({
            socket: `$XDG_RUNTIME_DIR/${door.socket}`,
            unit: door.unit,
            "Description=": door.description,
            dial: `mcpcat ${backend}${suffix ? `-${suffix}` : ""}`,
        }),
    );
    try {
        const mcp = await Mcp.open(await openDoor(backend, suffix));
        try {
            const [tools, resources, templates, prompts] = await Promise.all([
                mcp.tools(),
                mcp.list("resources/list", "resources"),
                mcp.list("resources/templates/list", "resourceTemplates"),
                mcp.list("prompts/list", "prompts"),
            ]);
            card.append(
                fold("handshake", handshake(mcp.handshake)),
                fold(`tools/list (${tools.length})`, toolTable(tools)),
                fold(`resources/list (${resources.length})`, resourceTable(resources, "uri")),
                fold(
                    `resources/templates/list (${templates.length})`,
                    resourceTable(templates, "uriTemplate"),
                ),
                fold(`prompts/list (${prompts.length})`, promptTable(prompts)),
            );
        } finally {
            mcp.close();
        }
    } catch (e) {
        card.append(el("p", { class: "answer failed" }, String(e)));
    }
    return card;
}

function fold(title: string, inside: Node): HTMLElement {
    return el("details", { class: "tool" }, el("summary", {}, el("code", {}, title)), inside);
}

/** The handshake's fields, the capabilities as their names, and the instructions as text. */
function handshake(result: any): HTMLElement {
    const { capabilities, serverInfo, instructions, ...rest } = result ?? {};
    const named = Object.entries(capabilities ?? {}).map(([name, value]) => {
        const flags = Object.entries((value as object) ?? {})
            .filter(([, on]) => on === true)
            .map(([flag]) => flag);
        return flags.length ? `${name} (${flags.join(", ")})` : name;
    });
    return el(
        "div",
        {},
        view({
            ...rest,
            ...(serverInfo ? { serverInfo: `${serverInfo.name} ${serverInfo.version ?? ""}`.trim() } : {}),
            capabilities: named.join(", "),
        }),
        instructions
            ? el("p", { class: "prose" }, el("strong", {}, "instructions: "), instructions)
            : null,
    );
}

/** Every tool, one row each, with one row under it per argument. */
function toolTable(tools: Tool[]): HTMLElement {
    return table(
        ["name", "argument", "type", "description"],
        tools.flatMap((tool) => [
            el(
                "tr",
                { class: "item" },
                el(
                    "td",
                    {},
                    el("code", {}, tool.name),
                    tool.title ? el("div", { class: "muted" }, tool.title) : null,
                ),
                el("td", {}),
                el("td", { class: "muted" }, hints(tool)),
                el("td", {}, tool.description),
            ),
            ...argumentRows(tool.inputSchema),
        ]),
    );
}

/** The rows for one schema's arguments: name, whether required, type, and description. */
function argumentRows(schema: Schema | undefined): HTMLElement[] {
    const required = new Set(schema?.required ?? []);
    return Object.entries(schema?.properties ?? {}).map(([name, property]) =>
        el(
            "tr",
            {},
            el("td", {}),
            el(
                "td",
                {},
                el("code", {}, name),
                required.has(name) ? el("em", { class: "required" }, " *") : null,
            ),
            el("td", { class: "muted" }, kind(property)),
            el("td", {}, property.description ?? ""),
        ),
    );
}

/** One argument's type in a few words: `string`, `one of a, b`, `list of string`, `integer, default 50`. */
function kind(schema: Schema & { anyOf?: Schema[] }): string {
    const consts = schema.oneOf?.map((choice) => choice.const).filter(Boolean);
    const base = schema.enum
        ? `one of ${schema.enum.join(", ")}`
        : consts?.length
          ? `one of ${consts.join(", ")}`
        : schema.anyOf
          ? schema.anyOf.map(kind).join(" or ")
          : schema.type === "array"
            ? `list of ${schema.items?.type ?? "string"}`
            : Array.isArray(schema.type)
              ? schema.type.join(" or ")
              : (schema.type ?? "any");
    return schema.default === undefined ? base : `${base}, default ${JSON.stringify(schema.default)}`;
}

/** The behaviour hints that are on, in words: `read only`, `destructive`, `open world`. */
function hints(tool: Tool): string {
    return Object.entries(tool.annotations ?? {})
        .filter(([, value]) => value === true)
        .map(([name]) => name.replace(/Hint$/, "").replace(/([A-Z])/g, " $1").toLowerCase().trim())
        .join(", ");
}

/** Every resource or template, one row each. */
function resourceTable(items: any[], address: "uri" | "uriTemplate"): HTMLElement {
    return table(
        [address, "name", "mimeType", "description"],
        items.map((item) =>
            el(
                "tr",
                { class: "item" },
                el("td", {}, el("code", {}, item[address] ?? "")),
                el("td", {}, item.title ?? item.name ?? ""),
                el("td", { class: "muted" }, item.mimeType ?? ""),
                el("td", {}, item.description ?? ""),
            ),
        ),
    );
}

/** Every prompt, one row each, with one row under it per argument. */
function promptTable(prompts: any[]): HTMLElement {
    return table(
        ["name", "argument", "required", "description"],
        prompts.flatMap((prompt) => [
            el(
                "tr",
                { class: "item" },
                el(
                    "td",
                    {},
                    el("code", {}, prompt.name),
                    prompt.title ? el("div", { class: "muted" }, prompt.title) : null,
                ),
                el("td", {}),
                el("td", {}),
                el("td", {}, prompt.description ?? ""),
            ),
            ...(prompt.arguments ?? []).map((arg: any) =>
                el(
                    "tr",
                    {},
                    el("td", {}),
                    el("td", {}, el("code", {}, arg.name)),
                    el("td", { class: "muted" }, arg.required ? "yes" : ""),
                    el("td", {}, arg.description ?? ""),
                ),
            ),
        ]),
    );
}

function table(columns: string[], rows: HTMLElement[]): HTMLElement {
    const empty = el("tr", {}, el("td", { colspan: columns.length, class: "empty" }, "none"));
    return el(
        "div",
        { class: "scroll" },
        el(
            "table",
            { class: "facts" },
            el("thead", {}, el("tr", {}, ...columns.map((column) => el("th", {}, column)))),
            el("tbody", {}, ...(rows.length ? rows : [empty])),
        ),
    );
}
