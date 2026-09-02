//! The slash commands a person picks, and the text each one hands to the model.
//!
//! Three jobs where the instruction is long and the order of the calls matters: what my day holds,
//! find me a slot, and what clashes. A command that wrapped one tool call would not be worth having,
//! because a person can ask for that in a sentence.
//!
//! No render function here reaches the server. Each reads the clock, so a command opens whether the
//! server answers or not, and so a range like "today" needs no arithmetic from the model. What the
//! calendars hold, the model fetches itself.
//!
//! None of them offers completion either. Every argument a person types here is a calendar name, a
//! date, or free text, and this backend mirrors nothing, so the only place a calendar name exists is
//! on the server. Completing one would be a request on every keystroke.

use mcp::{Ctx, Msg};
use net::Stamp;
use net::tz;

use crate::offered;

/// The clock, in the words the tools use, so a range like "tomorrow" needs no guess.
fn clock() -> String {
    let now = Stamp::now();
    let (zone, _) = tz::here(now);
    format!("It is {} here, in {zone}.", tz::format(now))
}

/// Names the calendar only when the person chose one.
fn in_calendar(ctx: &Ctx) -> String {
    match ctx.opt_str("calendar") {
        Some(calendar) => format!(" in the {calendar} calendar"),
        None => String::new(),
    }
}

/// Everything on for a day or a week, appointments and what is due, in one list.
///
/// The task step appears only while the task tools are on the calendar door. Switched off, they are
/// not in the model's tool list at all, and a prompt that named `list_todos` would be telling it to
/// call something it cannot see.
pub fn agenda(ctx: &Ctx) -> Result<Vec<Msg>, String> {
    let range = ctx.opt_str("range").unwrap_or("today");
    let (tasks_step, tasks_line) = if offered::offered().tasks {
        (
            "3. Call `list_todos` and take the ones due inside that window.\n",
            " Put anything due that has no time of day at the end, marked as due rather than \
             scheduled.",
        )
    } else {
        ("", "")
    };

    Ok(vec![Msg::user(format!(
        "Show me what I have on {range}{}. {}\n\n\
         1. Call `list_calendars` first: every other tool needs a calendar URL from it.\n\
         2. Call `list_events` for {range}.\n\
         {tasks_step}\n\
         Then give me one list in time order. For each: the time, or \"all day\", what it is, where \
         it is if that is set, and how long it runs.{tasks_line}\n\n\
         Say what the next thing is and how long from now it starts. Point out anything that \
         overlaps. Change nothing.",
        in_calendar(ctx),
        clock()
    ))])
}

/// Find a free slot, offer it, and book only what the person picked.
///
/// The order is the point: look, propose, wait, then write. A model asked to "put it in the diary"
/// tends to book its first guess, and a booking is a change to the person's calendar that they never
/// agreed to.
pub fn schedule(ctx: &Ctx) -> Result<Vec<Msg>, String> {
    let summary = ctx.str("summary")?;
    let length = ctx.str("length")?;
    let window = ctx.opt_str("window").unwrap_or("the next two weeks");

    Ok(vec![Msg::user(format!(
        "Find me a slot for \"{summary}\", {length} long, somewhere in {window}{}. {}\n\n\
         1. Call `list_calendars`, then `list_events` over {window} to see what is already there.\n\
         2. Work out where {length} is free. Keep to 09:00 to 17:00 on weekdays unless I say \
         otherwise, and leave a quarter of an hour either side of anything with a location, so there \
         is time to get there.\n\n\
         Offer me two or three, the best first, and say in one line why each works. Then stop and \
         wait.\n\n\
         Book nothing until I have picked one. When I have, call `create_event` for that slot and \
         tell me the uid. Write the time as a wall clock with its offset.",
        in_calendar(ctx),
        clock()
    ))])
}

/// What clashes, so a person can fix it before the day arrives.
pub fn conflicts(ctx: &Ctx) -> Result<Vec<Msg>, String> {
    let range = ctx.opt_str("range").unwrap_or("this week");

    Ok(vec![Msg::user(format!(
        "Check {range}{} for clashes. {}\n\n\
         1. Call `list_calendars`, then `list_events` for {range}.\n\
         2. Look for three things: appointments that overlap; appointments back to back with no gap \
         where both name a location, so there is no time to travel between them; and any day carrying \
         so much that it will not hold.\n\n\
         Report each one with both times and what clashes with what. Say what you would move and \
         where to, then stop. Move nothing and change nothing.",
        in_calendar(ctx),
        clock()
    ))])
}
