// Enough DOM helpers to write a page without a framework. When a view needs more than this — a message
// browser with virtualised scrolling, say — that is the moment to bring one in, not before.

type Attrs = Record<string, string | number | boolean | EventListener>;
type Child = Node | string | null | undefined | false;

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
    node.append(...children.filter((c): c is Node | string => Boolean(c)));
    return node;
}

export function fill(into: HTMLElement, ...children: Child[]): void {
    into.replaceChildren(...children.filter((c): c is Node | string => Boolean(c)));
}

/** Where a page puts itself, and where it says what went wrong. */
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
