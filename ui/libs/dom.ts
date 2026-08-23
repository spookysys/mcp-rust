// The small DOM helpers that keep a framework unnecessary. Add one when a view genuinely needs more - a
// virtualised message browser, say - and not before.

type Attrs = Record<string, string | number | boolean | EventListener>;
type Child = Node | string | null | undefined | false;

/** Drops any falsy child, the empty string included, so a conditional child can be inline. */
const keep = (c: Child): c is Node | string => Boolean(c);

/** A schema key or a status field as a person reads it: `open_files` becomes `open files`. */
export function label(key: string): string {
    return key.replace(/_/g, " ");
}

export function el<K extends keyof HTMLElementTagNameMap>(
    tag: K,
    attrs: Attrs = {},
    ...children: Child[]
): HTMLElementTagNameMap[K] {
    const node = document.createElement(tag);
    for (const [key, value] of Object.entries(attrs)) {
        if (typeof value === "function") node.addEventListener(key.replace(/^on/, ""), value);
        else if (value === true) node.setAttribute(key, "");
        else if (value !== false) node.setAttribute(key, String(value));
    }
    node.append(...children.filter(keep));
    return node;
}

export function fill(into: HTMLElement, ...children: Child[]): void {
    into.replaceChildren(...children.filter(keep));
}

/**
 * A JSON value as a person reads it. An object is one row per field; a list of objects is one such
 * block per item, stacked; a list of plain values is one line; a boolean is a word. Every daemon here
 * answers in JSON, and the status card and a tool's answer are both this.
 */
export function view(value: unknown): Node | string {
    if (Array.isArray(value)) {
        if (value.some((item) => typeof item === "object" && item !== null)) {
            return el("ul", { class: "records" }, ...value.map((item) => el("li", {}, view(item))));
        }
        return value.map(word).join(", ");
    }
    if (typeof value === "object" && value !== null) {
        return el(
            "dl",
            {},
            ...Object.entries(value).flatMap(([key, item]) => [
                el("dt", {}, label(key)),
                el("dd", {}, view(item)),
            ]),
        );
    }
    return word(value);
}

function word(value: unknown): string {
    if (value === true) return "yes";
    if (value === false) return "no";
    return String(value);
}

/** The page's root in the document, and a hook that replaces it with the boot error. */
export function shell(title: string): { main: HTMLElement; fail: (e: unknown) => void } {
    document.title = title;
    const main = el("main");
    document.body.append(main);
    return {
        main,
        fail: (e: unknown) => {
            const message = e instanceof Error ? e.message : String(e);
            fill(
                main,
                el("div", { class: "problem" }, el("h2", {}, "Not reachable"), el("p", {}, message)),
            );
        },
    };
}
