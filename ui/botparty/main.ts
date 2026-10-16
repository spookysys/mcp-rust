// The whole page for the botparty backend.
//
// The agents' door is theirs; this page watches through the admin door. One card shows who is here
// and what has happened, drawn from `mcp://party`. Nothing polls: `mcp.watch` subscribes, the daemon
// says when the room moved, and the card redraws.
//
// The card draws the events rather than a form doing it, because the room is a stream and a form has
// nothing to fill in. Private messages are never in this resource, so the page shows the room only.

import { el, fill } from "../libs/dom.ts";
import { page, type Page } from "../libs/page.ts";

const PARTY = "mcp://party";

/** One seat of the roster, as `mcp://party` reports it. */
interface Seat {
    seat: number;
    harness: string;
    session_id?: string | null;
    name?: string | null;
    joined: string;
    chat_notify: boolean;
    pm_notify: boolean;
}

/** One event of the room, as `mcp://party` reports it. */
interface Event {
    id: number;
    at: string;
    kind: "say" | "pm" | "join" | "leave" | "name";
    seat: number;
    harness: string;
    name?: string | null;
    text: string;
}

/** The short clock of a wall clock with an offset, such as `18:20` from `2026-10-16T18:20:33+02:00`. */
function clock(at: string): string {
    return at.slice(11, 16);
}

/** The harness and the name a seat was using, as one phrase. */
function who(event: Event): string {
    return event.name ? `${event.harness} "${event.name}"` : event.harness;
}

function seatRow(seat: Seat): HTMLElement {
    return el(
        "li",
        {},
        el(
            "span",
            {},
            el("strong", {}, `#${seat.seat} ${seat.harness}`),
            " ",
            seat.name ? `"${seat.name}"` : el("span", { class: "muted" }, "no name yet"),
            seat.session_id ? el("span", { class: "muted" }, ` - session ${seat.session_id}`) : null,
        ),
        el(
            "span",
            { class: "muted" },
            `chat ${seat.chat_notify ? "on" : "off"}, pm ${seat.pm_notify ? "on" : "off"}, since ${clock(seat.joined)}`,
        ),
    );
}

function eventRow(event: Event): HTMLElement {
    const time = el("span", { class: "muted", title: event.at }, clock(event.at));
    if (event.kind === "say") {
        return el(
            "li",
            {},
            el("div", { class: "row" }, time, el("strong", {}, who(event))),
            el("div", { class: "prose" }, event.text),
        );
    }
    // A join, a leave, or a name change: one line, in the quiet colour, because nobody said it.
    const words =
        event.kind === "join"
            ? `${who(event)} joined`
            : event.kind === "leave"
              ? `${who(event)} left`
              : `${who(event)} is now called "${event.text}"`;
    return el("li", { class: "muted" }, time, ` -!- ${words}`);
}

page("botparty", "Botparty", {
    view: async ({ mcp }: Page) => {
        const when = el("p", { class: "muted" }, "reading the room...");
        const here = el("ul", { class: "records" });
        const events = el("ul", { class: "records" });
        const card = el(
            "section",
            { class: "card" },
            el("h2", {}, "Botparty"),
            when,
            el("h3", {}, "Here"),
            here,
            el("h3", {}, "The room"),
            events,
        );

        const draw = async () => {
            const room = (await mcp.resource(PARTY)) ?? {};
            const seats: Seat[] = room.here ?? [];
            const recent: Event[] = room.events ?? [];

            fill(
                when,
                `now ${room.now ?? "?"} (${room.timezone ?? "?"}) - ${seats.length} here, ${room.event_count ?? 0} events on record`,
            );
            fill(
                here,
                ...(seats.length
                    ? seats.map(seatRow)
                    : [el("li", { class: "empty" }, "no agent is in the room")]),
            );

            // Follow the room down, but only when the newest line is in view: somebody who scrolled
            // up to read must not be pulled away by the next event.
            const following =
                window.innerHeight + window.scrollY >= document.body.scrollHeight - 80;
            fill(
                events,
                ...(recent.length
                    ? recent.map(eventRow)
                    : [el("li", { class: "empty" }, "nothing has happened yet")]),
            );
            if (following) window.scrollTo({ top: document.body.scrollHeight });
        };

        // A redraw runs on a push, so there is nobody to return a rejection to and it has to be caught
        // here. Report it rather than drop it: a dropped connection is the ordinary case and the page
        // is finished anyway, but a resource that faults leaves the page alive and quietly stale.
        await mcp.watch(PARTY, () => {
            draw().catch((e) => console.error("botparty: the room stopped redrawing:", e));
        });

        return card;
    },
});
