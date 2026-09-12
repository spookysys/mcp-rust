// The Media captions page: the free page, plus a panel for each list of records the status reports.
//
// A provider is added, changed and removed in one panel, and that panel opens on its "New
// provider" entry: a person comes to this page to set a provider up, and the ones already there
// are a pick away. Testing one has no panel: `test_provider` is a provider *and* a model, which is
// exactly what Selected Models already has picked, so its Test button is the one way in and the
// tool is listed in `own` to keep a second, worse one off the page.
//
// A kind is changed or reset, and the set of kinds is fixed, so that panel has no "New" entry. Its
// settings differ by kind - `long_edge` means nothing to `music` - so the form is `sparse`: a field
// the picked kind does not carry is left out rather than shown empty. `hint: "takes"` puts what the
// kind accepts under the picker, since the name alone does not say whether a GIF counts as a
// picture or a video.
//
// The Selected Models panel names which provider and model does the work for `caption` and for
// `batch`. `update_slot`'s schema lists every provider and every model as a fallback for an agent
// calling it fresh, but a Cockpit page fetches the tool list once at load, so those choices go
// stale the moment a provider is added, removed, or edited. `wireSelectedModels` below is this
// panel's own fix: it redraws `provider`'s options from the live status card, not the schema, and
// narrows `model` to whichever provider is currently picked, on every field change and on every
// status push. It stays here, and not in `ui/libs`, because this shape - one field narrowing to a
// sibling field's pick, read from the status rather than the schema - is not a thing another
// backend has needed yet, and a library concept guessed at for one caller is worse than none.
//
// The library draws all three panels from these declarations; what each tool is called is knowledge
// that belongs here.
//
// The prompt field of `update_kind` declares `format: "multiline"`, so its box is a textarea. Nothing
// else here needs a view a form cannot give.

import { STATUS } from "../libs/card.ts";
import { el, fill } from "../libs/dom.ts";
import type { Mcp, Tool } from "../libs/mcp.ts";
import { type Page, page } from "../libs/page.ts";
import { type Records, owned, recordPanel } from "../libs/panel.ts";

const PROVIDERS: Records = {
    title: "Providers",
    list: "providers",
    key: "provider",
    shows: "provider",
    add: "add_provider",
    update: "update_provider",
    actions: ["remove_provider"],
    startsNew: true,
};

const KINDS: Records = {
    title: "Kinds",
    list: "kinds",
    key: "kind",
    shows: "kind",
    update: "update_kind",
    reset: "reset_kind",
    sparse: true,
    hint: "takes",
};

const SLOTS: Records = {
    title: "Selected Models",
    list: "slots",
    key: "slot",
    shows: "slot",
    update: "update_slot",
};

/**
 * Keeps `provider` and `model` current against the live status card rather than the tool schema
 * `recordPanel` built them from, which is only ever as fresh as the page's one `tools/list` call.
 * `provider`'s own options are redrawn from `status.providers` outright; `model`'s are narrowed to
 * whichever provider is currently picked. Both redraw on a field change, on the panel's own picker
 * switching between the two slots, and on every status push, so an edit made in the Providers
 * panel is reflected here without a reload.
 */
function wireSelectedModels(mcp: Mcp, panel: HTMLElement, status: Record<string, unknown>): void {
    const providerControl = () => panel.querySelector('[name="provider"]');
    const modelControl = () => panel.querySelector('[name="model"]');
    const providers = () => (status.providers as Record<string, unknown>[] | undefined) ?? [];

    const refreshProviders = () => {
        const control = providerControl();
        if (!(control instanceof HTMLSelectElement)) return;
        const was = control.value;
        fill(
            control,
            ...providers().map((p) => {
                const name = String(p.provider);
                return el("option", { value: name, selected: name === was }, name);
            }),
        );
    };
    const refreshModels = () => {
        const provider = providerControl();
        const model = modelControl();
        const picker = panel.querySelector("select.picker");
        if (!(provider instanceof HTMLSelectElement) || !(model instanceof HTMLSelectElement)) return;
        const found = providers().find((p) => p.provider === provider.value);
        // Each slot draws from its own list: a provider may serve a model for `caption` that its
        // batch API does not take, and a provider with no batch API has no batch models at all.
        const slot = picker instanceof HTMLSelectElement ? picker.value : "synchronous";
        const field = slot === "batch" ? "batch_models" : "synchronous_models";
        const models = (found?.[field] as string[] | undefined) ?? [];
        const was = model.value;
        fill(model, ...models.map((m) => el("option", { value: m, selected: m === was }, m)));
    };
    const refreshBoth = () => {
        refreshProviders();
        refreshModels();
    };

    panel.querySelector("select.picker")?.addEventListener("change", refreshBoth);
    panel.addEventListener("change", (event) => {
        if (event.target instanceof HTMLSelectElement && event.target.name === "provider") refreshModels();
    });
    refreshBoth();

    mcp.watch(STATUS, () => {
        mcp.resource(STATUS)
            .then((latest) => {
                status.providers = latest?.providers ?? [];
                refreshBoth();
            })
            .catch((e) => console.error("selected models: could not re-read providers:", e));
    }).catch((e) => console.error("selected models: could not subscribe:", e));
}

/**
 * A Test button beside Selected Models' own Save changes. It asks `test_provider` with whatever
 * the two boxes name at that moment, not with what the slot was last saved as, so a pairing can be
 * proved before it is kept. The library's `also` cannot do this: it sends the picked record's key
 * and nothing else, and this needs two of the form's own fields, so the button is built here.
 */
function addSlotTest(mcp: Mcp, panel: HTMLElement, tools: Tool[]): void {
    if (!tools.some((tool) => tool.name === "test_provider")) return;
    const form = panel.querySelector("form");
    const row = form?.querySelector(".row");
    const answer = form?.querySelector(".answer");
    if (!row || !(answer instanceof HTMLElement)) return;

    const say = (text: string, failed: boolean, running = false) => {
        answer.classList.toggle("failed", failed);
        answer.classList.toggle("running", running);
        fill(answer, text);
    };
    const button = el("button", { type: "button" }, "Test");
    button.addEventListener("click", () => {
        const provider = panel.querySelector('[name="provider"]');
        const model = panel.querySelector('[name="model"]');
        if (!(provider instanceof HTMLSelectElement) || !(model instanceof HTMLSelectElement)) return;
        if (!provider.value || !model.value) {
            say("Choose a provider and a model first.", true);
            return;
        }
        // On the batch slot, `batch` also has it list the provider's batches: that endpoint is a
        // different one from the chat path, and a provider can answer the second and not the first.
        const picker = panel.querySelector("select.picker");
        const batch = picker instanceof HTMLSelectElement && picker.value === "batch";
        button.disabled = true;
        say(`Testing ${provider.value}/${model.value}...`, false, true);
        mcp.call("test_provider", { provider: provider.value, model: model.value, batch })
            .then(({ text, failed }) => say(text, failed))
            .catch((e) => say(String(e), true))
            .finally(() => {
                button.disabled = false;
            });
    });
    row.append(button);
}

page("mediacaption", "Media captions", {
    // `test_provider` has no panel of its own; the Test button under Selected Models calls it.
    own: [...owned(PROVIDERS, KINDS, SLOTS), "test_provider"],
    notes: {
        Work: "A `batch` call leaves its items with the provider for hours, and the daemon fetches \
               the answers behind whatever call comes next - so in normal use there is nothing to \
               do here, and captions land on their own. These two are for looking in on that: \
               Check the batches asks every provider right now whether its batches have finished, \
               instead of waiting for the next call to carry the question, which costs nothing and \
               is what to press when you are expecting results. List the work shows what is still \
               waiting at a provider, what failed, and the last caption that landed. Neither one \
               captions anything or spends money.",
    },
    view: ({ mcp, status, tools }: Page) => {
        const providers = recordPanel(mcp, status, tools, PROVIDERS);
        const slots = recordPanel(mcp, status, tools, SLOTS);
        wireSelectedModels(mcp, slots, status);
        addSlotTest(mcp, slots, tools);
        return el(
            "div",
            {},
            providers,
            recordPanel(mcp, status, tools, KINDS),
            slots,
        );
    },
});
