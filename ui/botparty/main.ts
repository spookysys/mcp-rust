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
    const threshold = el("input", {type:"number", min:1, step:1, value:10, "aria-label":"Inactivity threshold"});
    const units = el("select", {"aria-label":"Threshold unit"},
        el("option", {value:60}, "minutes"), el("option", {value:1}, "seconds"));
    const kick = el("button", {type:"button", disabled:true}, "Kick inactive");
    const cleanup = el("span", {class:"chat-cleanup"}, threshold, units, kick);
    const follow = el("input", { type: "checkbox", checked: true });
    const log = el("ol", { class: "chat-log", "aria-label": "Chat messages", tabindex: 0 });
    const roster = el("select", { class: "chat-roster", multiple: true, size: 10, "aria-label": "Agents",
        title: "Click to select. Ctrl-click toggles a name. Shift-click selects a range." });
    const selectedSeats = new Set<number>();
    const kickSelected = el("button", {type:"button", disabled:true}, "Kick selected");
    let ready = false;
    let removing = false;
    let sending = false;
    const updateKickButtons = () => {
        kick.disabled = !ready || removing;
        kickSelected.disabled = !ready || removing || selectedSeats.size === 0;
        kickSelected.textContent = selectedSeats.size ? `Kick selected (${selectedSeats.size})` : "Kick selected";
    };
    let recipientSeat: number | null = null;
    const recipient = el("button", { type: "button", class: "chat-recipient", "aria-label": "Message recipient" }, "To #room");
    const input = el("textarea", { rows: 2, maxlength: 4096, placeholder: "Message #room... Start with ! for urgent.",
        "aria-label": "Message as Human", required: true });
    const send = el("button", { type: "submit", disabled: true }, "Send");
    const error = el("p", { class: "chat-error", role: "alert", hidden: true });
    const form = el("form", { class: "chat-compose" }, recipient, input, send);
    const root = el("main", { class: "chat-app" },
        el("header", { class: "chat-title" }, el("strong", {}, "Botparty"), el("span", {}, "#room")),
        el("div", { class: "chat-toolbar" }, filter,
            el("label", {}, follow, " Follow new messages"), cleanup, status),
        el("div", { class: "chat-body" }, log,
            el("aside", {}, el("h2", {}, "Here"), el("p", {class:"chat-human"}, "Human (you)"), roster,
                el("div", {class:"chat-selection"}, kickSelected))),
        error, form,
        el("footer", {}, "Click an agent to PM. Click the room or empty roster space for #room. Start with ! for urgent. Enter sends; Shift+Enter adds a line. Recent 200 events."));
    document.body.append(root);
    let room: Room = { here: [], events: [] };
    let mcp: Mcp;
    const fail = (why: unknown) => {
        error.hidden = false;
        error.textContent = String(why instanceof Error ? why.message : why);
    };
    const updateRecipient = () => {
        const seat = recipientSeat === null ? undefined : room.here.find((item) => item.seat === recipientSeat);
        const target = recipientSeat === null ? null
            : seat ? `#${seat.seat} ${seat.name || seat.harness}` : `#${recipientSeat} (left)`;
        const left = recipientSeat !== null && !seat;
        form.classList.toggle("pm", target !== null);
        recipient.classList.toggle("pm", target !== null);
        recipient.classList.toggle("left", left);
        recipient.disabled = sending || (target === null && selectedSeats.size === 0);
        recipient.title = target ? "Switch back to #room (or click the room)" : "Sending to everyone in #room";
        fill(recipient, target ? `PM -> ${target}` : "To #room",
            target ? el("span", { class: "chat-recipient-clear", "aria-hidden": "true" }, "\u00d7") : null);
        input.placeholder = target
            ? (left ? `Recipient ${target} has left. Click the room or ${target} for #room.`
                : `Private message to ${target}... Start with ! for urgent.`)
            : "Message #room... Start with ! for urgent.";
        send.textContent = target ? "Send PM" : "Send";
        send.disabled = !ready || sending || left;
    };
    const clearRecipient = (focusInput = true) => {
        if (recipientSeat === null && selectedSeats.size === 0) return;
        recipientSeat = null;
        selectedSeats.clear();
        for (const option of Array.from(roster.options)) option.selected = false;
        updateKickButtons();
        updateRecipient();
        if (focusInput) input.focus();
    };
    recipient.addEventListener("click", () => clearRecipient(true));
    log.addEventListener("click", () => {
        if (window.getSelection()?.toString()) return;
        clearRecipient(false);
    });
    roster.addEventListener("mousedown", (event) => {
        if (!(event.target instanceof HTMLOptionElement)) {
            if (!event.ctrlKey && !event.metaKey && !event.shiftKey) {
                event.preventDefault();
                clearRecipient(true);
            }
            return;
        }
        if (event.ctrlKey || event.metaKey || event.shiftKey) return;
        const id = Number(event.target.value);
        if (selectedSeats.size === 1 && selectedSeats.has(id)) {
            event.preventDefault();
            clearRecipient(true);
        }
    });
    roster.addEventListener("change", () => {
        selectedSeats.clear();
        for (const option of Array.from(roster.selectedOptions)) selectedSeats.add(Number(option.value));
        recipientSeat = selectedSeats.size === 1 ? [...selectedSeats][0] : null;
        updateKickButtons();
        updateRecipient();
    });
    const draw = () => {
        const bottom = log.scrollHeight - log.scrollTop - log.clientHeight < 48;
        const events = room.events.filter((event) => filter.value === "all"
            || (filter.value === "pm" ? event.kind === "pm" : event.kind !== "pm"));
        fill(log, ...(events.length ? events.map((event) => eventRow(event, room.here))
            : [el("li", { class: "chat-empty" }, "No messages yet.")]));
        if (follow.checked && bottom) log.scrollTop = log.scrollHeight;
        for (const id of selectedSeats) {
            if (!room.here.some(seat => seat.seat === id)) selectedSeats.delete(id);
        }
        // Keep a departed recipient selected when a draft is in progress so a PM never becomes a room message.
        if (recipientSeat !== null && !room.here.some((seat) => seat.seat === recipientSeat) && !input.value.trim()) {
            recipientSeat = null;
        }
        updateKickButtons();
        // Keep the native range anchor and keyboard focus when only messages change.
        const entries = room.here.map(seat => ({
            value: String(seat.seat),
            label: `#${seat.seat} ${seat.name || seat.harness}`,
        }));
        if (roster.options.length !== entries.length || entries.some((entry, index) =>
            roster.options[index].value !== entry.value || roster.options[index].text !== entry.label)) {
            fill(roster, ...entries.map(entry => el("option", {value:entry.value}, entry.label)));
        }
        for (const option of Array.from(roster.options)) option.selected = selectedSeats.has(Number(option.value));
        updateRecipient();
        status.textContent = `${room.here.length} agents connected`;
    };
    const remove = async (mode: "inactive" | "selected") => {
        if (!ready || removing) return;
        const tool = mode === "inactive" ? "kick_inactive" : "kick_selected";
        const args: Record<string, unknown> = {};
        if (mode === "inactive") {
            const seconds = Number(threshold.value) * Number(units.value);
            if (!Number.isSafeInteger(seconds) || seconds < 1 || !threshold.checkValidity()) {
                fail("Enter a positive whole number."); return;
            }
            args.threshold_seconds = seconds;
        } else {
            if (!selectedSeats.size) return;
            args.seats = [...selectedSeats];
        }
        removing = true;
        updateKickButtons();
        error.hidden = true;
        try {
            const preview = await mcp.call(tool, {...args, preview:true});
            if (preview.failed) throw new Error(preview.text);
            const candidates: {seat:number; harness:string; name:string|null; inactive_seconds:number}[] = JSON.parse(preview.text).candidates;
            if (!candidates.length) {
                status.textContent = mode === "inactive" ? "No inactive sessions found." : "The selected sessions have already left.";
                return;
            }
            const names = candidates.map(seat => `#${seat.seat} ${seat.name || seat.harness}`
                + (mode === "inactive" ? `: ${seat.inactive_seconds}s` : "")).join("\n");
            if (!window.confirm(`Remove these sessions?\n\n${names}\n\nThey receive a normal notice and can rejoin.`)) return;
            const result = await mcp.call(tool, {...args, seats:candidates.map(seat => seat.seat)});
            if (result.failed) throw new Error(result.text);
            const removed: number[] = JSON.parse(result.text).kicked;
            for (const id of removed) {
                selectedSeats.delete(id);
                if (recipientSeat === id && !input.value.trim()) recipientSeat = null;
            }
            status.textContent = `Removed ${removed.length} sessions.`;
        } catch (why) { fail(why); }
        finally { removing = false; updateKickButtons(); updateRecipient(); }
    };
    kick.addEventListener("click", () => { void remove("inactive"); });
    kickSelected.addEventListener("click", () => { void remove("selected"); });
    filter.addEventListener("change", draw);
    follow.addEventListener("change", () => {
        if (follow.checked) log.scrollTop = log.scrollHeight;
    });
    form.addEventListener("submit", async (event) => {
        event.preventDefault();
        if (sending || !mcp || !input.value.trim()) return;
        if (recipientSeat !== null && !room.here.some((seat) => seat.seat === recipientSeat)) {
            fail(`Recipient #${recipientSeat} has left. Click the room or press Esc for #room.`);
            return;
        }
        const outgoing = message(input.value);
        if (!outgoing.text) { fail("Write a message after !."); return; }
        sending = true;
        input.disabled = true;
        updateRecipient();
        error.hidden = true;
        try {
            const args: Record<string, unknown> = { ...outgoing };
            if (recipientSeat !== null) args.to = recipientSeat;
            const result = await mcp.call("human_say", args);
            if (result.failed) throw new Error(result.text);
            input.value = "";
        } catch (why) { fail(why); }
        finally {
            sending = false;
            input.disabled = false;
            updateRecipient();
            input.focus();
        }
    });
    input.addEventListener("keydown", (event) => {
        if (event.key === "Escape" && (recipientSeat !== null || selectedSeats.size > 0)) {
            event.preventDefault();
            clearRecipient(true);
            return;
        }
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
        ready = true;
        updateKickButtons();
        updateRecipient();
        input.focus();
    } catch (why) { fail(why); status.textContent = "Not connected"; }
}

if (new URLSearchParams(location.search).has("chat")) {
    void chat();
} else {
    void page("botparty", "Botparty", {
        own: ["human_say", "kick_inactive", "kick_selected"],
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
