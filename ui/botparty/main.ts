import "./chat.css";
import { message } from "./message.ts";
import { el, fill } from "../libs/dom.ts";
import { Mcp } from "../libs/mcp.ts";
import { page } from "../libs/page.ts";
import { openDoor } from "../libs/transport.ts";

const PARTY = "mcp://party";

interface Seat {
    seat: number;
    harness: string;
    name: string | null;
}

interface ChatEvent {
    id: number;
    at: string;
    kind: "say" | "pm" | "join" | "leave" | "name";
    seat: number;
    harness: string;
    name: string | null;
    to: number | null;
    text: string;
    priority?: "normal" | "urgent";
}

interface Room {
    here: Seat[];
    events: ChatEvent[];
}

function who(event: ChatEvent): string {
    return event.seat === 0
        ? event.harness === "Botparty"
            ? "Botparty"
            : "Human"
        : `#${event.seat} ${event.name || event.harness}`;
}

function eventRow(event: ChatEvent, seats: Seat[]): HTMLElement {
    let words: Node | string;
    if (event.kind === "say" || event.kind === "pm") {
        const recipient = seats.find((seat) => seat.seat === event.to);
        const target = event.to === 0 ? "Human"
            : `#${event.to}${recipient?.name ? ` ${recipient.name}` : ""}`;
        const destination = event.kind === "pm" ? ` -> ${target} (PM)` : "";
        words = el("span", {},
            ...(event.priority === "urgent" ? [el("span", { class: "chat-priority" }, "! Urgent ")] : []),
            el("strong", {}, `${who(event)}${destination}: `), event.text);
    } else {
        const action = event.kind === "join" ? "joined" : event.kind === "leave" ? "left"
            : `is now called "${event.text}"`;
        words = `${who(event)} ${action}`;
    }
    return el("li", { class: `chat-event ${event.kind}${event.priority === "urgent" ? " urgent" : ""}`, "data-event": event.id },
        el("time", { datetime: event.at, title: event.at }, event.at.slice(11, 19)), words);
}

async function chat(): Promise<void> {
    document.body.classList.add("chat-window");
    document.title = "Botparty chat";
    const status = el("span", { class: "chat-status", role: "status" }, "Connecting...");
    const filter = el("select", { "aria-label": "Show messages" },
        el("option", { value: "all" }, "All activity"),
        el("option", { value: "room" }, "Room only"),
        el("option", { value: "pm" }, "PMs only"));
    const threshold = el("input", {type:"number", min:1, step:1, value:30, "aria-label":"Inactivity threshold"});
    const units = el("select", {"aria-label":"Threshold unit"},
        el("option", {value:60}, "minutes"), el("option", {value:1}, "seconds"));
    const kick = el("button", {type:"button", disabled:true}, "Kick inactive");
    const cleanup = el("span", {class:"chat-cleanup"}, threshold, units, kick);
    const follow = el("input", { type: "checkbox", checked: true });
    const log = el("ol", { class: "chat-log", "aria-label": "Chat messages", tabindex: 0 });
    const roster = el("ul", { class: "chat-roster" });
    const recipient = el("select", { id: "recipient", "aria-label": "Message recipient" },
        el("option", { value: "" }, "#room"));
    const input = el("textarea", { rows: 2, maxlength: 4096, placeholder: "Message as Human... Start with ! for urgent.",
        "aria-label": "Message as Human", required: true });
    const send = el("button", { type: "submit", disabled: true }, "Send");
    const error = el("p", { class: "chat-error", role: "alert", hidden: true });
    const form = el("form", { class: "chat-compose" },
        el("label", { for: "recipient" }, "Human to"), recipient, input, send);
    const root = el("main", { class: "chat-app" },
        el("header", { class: "chat-title" }, el("strong", {}, "Botparty"), el("span", {}, "#room")),
        el("div", { class: "chat-toolbar" }, filter,
            el("label", {}, follow, " Follow new messages"), cleanup, status),
        el("div", { class: "chat-body" }, log,
            el("aside", {}, el("h2", {}, "Here"), roster)),
        error, form,
        el("footer", {}, "Start with ! for urgent. Enter sends; Shift+Enter adds a line. Recent 200 events."));
    document.body.append(root);
    let room: Room = { here: [], events: [] };
    let mcp: Mcp;
    const fail = (why: unknown) => {
        error.hidden = false;
        error.textContent = String(why instanceof Error ? why.message : why);
    };
    const draw = () => {
        const bottom = log.scrollHeight - log.scrollTop - log.clientHeight < 48;
        const events = room.events.filter((event) => filter.value === "all"
            || (filter.value === "pm" ? event.kind === "pm" : event.kind !== "pm"));
        fill(log, ...(events.length ? events.map((event) => eventRow(event, room.here))
            : [el("li", { class: "chat-empty" }, "No messages yet.")]));
        if (follow.checked && bottom) log.scrollTop = log.scrollHeight;
        fill(roster, el("li", { class: "human" }, "Human (you)"), ...room.here.map((seat) => {
            const button = el("button", { type: "button", title: `Send a PM to #${seat.seat}` },
                el("strong", {}, `#${seat.seat} ${seat.name || seat.harness}`),
                el("small", {}, seat.harness));
            button.addEventListener("click", () => { recipient.value = String(seat.seat); input.focus(); });
            return el("li", {}, button);
        }));
        const selected = recipient.value;
        fill(recipient, el("option", { value: "" }, "#room"), ...room.here.map((seat) =>
            el("option", { value: seat.seat }, `PM: #${seat.seat} ${seat.name || seat.harness}`)));
        // Keep a departed recipient selected. A draft PM must never become a room message.
        if (selected && !room.here.some((seat) => String(seat.seat) === selected)) {
            recipient.append(el("option", { value: selected }, `PM: #${selected} (left)`));
        }
        recipient.value = selected;
        status.textContent = `${room.here.length} agents connected`;
    };
    kick.addEventListener("click", async () => {
        const seconds = Number(threshold.value) * Number(units.value);
        if (!Number.isSafeInteger(seconds) || seconds < 1 || !threshold.checkValidity()) {
            fail("Enter a positive whole number."); return;
        }
        kick.disabled = true;
        error.hidden = true;
        try {
            const preview = await mcp.call("kick_inactive", {threshold_seconds:seconds, preview:true});
            if (preview.failed) throw new Error(preview.text);
            const candidates: {seat:number; harness:string; name:string|null; inactive_seconds:number}[] = JSON.parse(preview.text).candidates;
            if (!candidates.length) { status.textContent = "No inactive sessions found."; return; }
            const names = candidates.map(seat => `#${seat.seat} ${seat.name || seat.harness}: ${seat.inactive_seconds}s`).join("\n");
            if (!window.confirm(`Remove these sessions?\n\n${names}\n\nThey receive a normal notice and can rejoin.`)) return;
            const result = await mcp.call("kick_inactive", {threshold_seconds:seconds, seats:candidates.map(seat => seat.seat)});
            if (result.failed) throw new Error(result.text);
            status.textContent = `Removed ${JSON.parse(result.text).kicked.length} sessions.`;
        } catch (why) { fail(why); }
        finally { kick.disabled = false; }
    });
    filter.addEventListener("change", draw);
    follow.addEventListener("change", () => {
        if (follow.checked) log.scrollTop = log.scrollHeight;
    });
    let sending = false;
    form.addEventListener("submit", async (event) => {
        event.preventDefault();
        if (sending || !mcp || !input.value.trim()) return;
        const outgoing = message(input.value);
        if (!outgoing.text) { fail("Write a message after !."); return; }
        sending = true;
        send.disabled = true;
        input.disabled = true;
        recipient.disabled = true;
        error.hidden = true;
        try {
            const args: Record<string, unknown> = { ...outgoing };
            if (recipient.value) args.to = Number(recipient.value);
            const result = await mcp.call("human_say", args);
            if (result.failed) throw new Error(result.text);
            input.value = "";
        } catch (why) { fail(why); }
        finally {
            sending = false;
            send.disabled = false;
            input.disabled = false;
            recipient.disabled = false;
            input.focus();
        }
    });
    input.addEventListener("keydown", (event) => {
        if (event.key === "Enter" && !event.shiftKey && !event.isComposing) {
            event.preventDefault();
            form.requestSubmit();
        }
    });
    try {
        mcp = await Mcp.open(await openDoor("botparty"));
        // Serialize refreshes so a slower response cannot replace newer messages.
        let refreshing = false;
        let pending = false;
        const refresh = async () => {
            pending = true;
            if (refreshing) return;
            refreshing = true;
            try {
                while (pending) {
                    pending = false;
                    room = await mcp.resource(PARTY);
                    draw();
                }
            } catch (why) { fail(why); status.textContent = "Connection error"; }
            finally { refreshing = false; }
        };
        await mcp.watch(PARTY, () => { void refresh(); });
        send.disabled = false;
        kick.disabled = false;
        input.focus();
    } catch (why) { fail(why); status.textContent = "Not connected"; }
}

if (new URLSearchParams(location.search).has("chat")) {
    void chat();
} else {
    void page("botparty", "Botparty", {
        own: ["human_say", "kick_inactive"],
        view: () => {
            const url = new URL("index.html?chat=1", location.href).href;
            const launch = el("button", { type: "button", class: "chat-launch" }, "Open chat window");
            const notice = el("p", { role: "status" });
            launch.addEventListener("click", () => {
                const popup = window.open(url, "botparty-chat", "popup,width=1040,height=720");
                if (popup) popup.focus();
                else notice.textContent = "The browser blocked the window. Use Open in new tab.";
            });
            return el("section", { class: "card" }, el("h2", {}, "Chat with your agents"),
                el("p", {}, "Follow the room and PMs, and chat as Human in a separate window."),
                el("div", { class: "row" }, launch,
                    el("a", { class: "chat-launch", href: url, target: "_blank", rel: "noopener" }, "Open in new tab")), notice);
        },
    });
}
