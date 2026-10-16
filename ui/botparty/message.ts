/** A leading ! requests urgent delivery. The badge replaces it in the chat. */
export function message(draft: string): { text: string; priority: "normal" | "urgent" } {
    const text = draft.trim();
    return text.startsWith("!")
        ? { text: text.slice(1).trimStart(), priority: "urgent" }
        : { text, priority: "normal" };
}
