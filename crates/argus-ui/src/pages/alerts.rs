use argus_model::{Event, RuleInfo, names_source};
use leptos::prelude::*;
use leptos::task::spawn_local;

use crate::api;
use crate::components::{AlertList, label, sev_icon};
use crate::format;
use crate::store::use_store;

#[component]
pub fn AlertsPage() -> impl IntoView {
    let store = use_store();
    let rules = RwSignal::new(Vec::<RuleInfo>::new());

    store.refresh_events();
    spawn_local(async move {
        if let Ok(list) = api::get::<Vec<RuleInfo>>("/api/v1/rules").await {
            let _ = rules.try_set(list);
        }
    });
    let refresh = Memo::new(move |_| (store.clock.get() / 10_000.0).floor() as i64);
    Effect::new(move |previous: Option<()>| {
        refresh.track();
        if previous.is_some() {
            store.refresh_events();
        }
    });

    let clear = move |_| {
        spawn_local(async move {
            match api::send("/api/v1/events/clear", &serde_json::json!({})).await {
                Ok(()) => store.events.set(Vec::new()),
                Err(failure) => store.notify(format!("Not cleared, {failure}")),
            }
        });
    };
    let history_item = move |event: Event| {
        let note = if event.note.is_empty() { String::new() } else { format!(", {}", event.note) };
        let meta = format!("{}, {}, {}{note}", format::day_label(event.time as f64, store.now()), format::hhmm(event.time as f64), event.kind);
        view! {
            <li>
                {sev_icon(event.severity)}
                <div>
                    <div>{(!names_source(&event.target, &event.text)).then(|| view! { <b>{event.target.clone()}</b> })}{event.text.clone()}</div>
                    <div class="meta">{meta}</div>
                </div>
            </li>
        }
    };

    view! {
        <section>
            <div class="sec-head">
                <h2>"Active"</h2>
            </div>
            <AlertList acknowledge=true/>
        </section>
        <section>
            <div class="sec-head">
                <h2>"History"</h2>
                <Show when=move || !store.events.with(Vec::is_empty)>
                    <button class="btn small" type="button" on:click=clear>"Clear"</button>
                </Show>
            </div>
            <Show when=move || !store.events.with(Vec::is_empty) fallback=|| view! { <p class="empty-note">"Nothing happened yet."</p> }>
                <ol class="history">
                    <For each=move || store.events.get() key=|event| event.id.clone() children=history_item/>
                </ol>
            </Show>
        </section>
        <section>
            <div class="sec-head">
                <h2>"Rules"</h2>
                <a class="btn small" href="#/settings/rules">"Change rules"</a>
            </div>
            <div class="tbl-wrap stack single">
                <table>
                    <thead>
                        <tr><th>"Rule"</th><th>"Message"</th></tr>
                    </thead>
                    <tbody>
                        {move || rules.get().into_iter().map(|rule| view! {
                            <tr>
                                <td><span class="check-name">{rule.name}</span><span class="sub">{format!("{} · {}", rule.scope, label(rule.severity))}</span></td>
                                <td class="condition"><span class="message">{template(&rule.message)}</span><span class="sub">{rule.condition}</span></td>
                            </tr>
                        }).collect_view()}
                    </tbody>
                </table>
            </div>
        </section>
    }
}

fn template(text: &str) -> impl IntoView + use<> {
    let mut parts = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find('{') {
        let Some(end) = rest[start..].find('}').map(|end| start + end) else { break };
        parts.push((rest[..start].to_string(), false));
        parts.push((rest[start + 1..end].to_string(), true));
        rest = &rest[end + 1..];
    }
    parts.push((rest.to_string(), false));
    parts
        .into_iter()
        .filter(|(text, _)| !text.is_empty())
        .map(|(text, placeholder)| if placeholder { view! { <span class="ph">{text}</span> }.into_any() } else { text.into_any() })
        .collect_view()
}
