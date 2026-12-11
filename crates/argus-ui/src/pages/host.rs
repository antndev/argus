use argus_model::{HostSummary, Severity, metric_key as key};
use leptos::prelude::*;

use crate::charts::{Chart, ChartSpec, Unit};
use crate::components::{AlertList, Pill, check_severity, picker, platform, report_status, segmented, service_row};
use crate::format;
use crate::icons;
use crate::store::{Range, latest, limit, temperatures, use_store};

fn threshold(spec: ChartSpec, value: Option<f64>, text: impl Fn(f64) -> String) -> ChartSpec {
    match value {
        Some(value) => spec.threshold(value, text(value)),
        None => spec,
    }
}

fn interfaces(host: &HostSummary) -> Vec<(String, String)> {
    let mut list: Vec<(String, String)> = host
        .latest
        .iter()
        .filter(|m| m.group == "net" && m.field == "rx")
        .map(|m| {
            let description = host.inventory.interfaces.iter().find(|i| i.name == m.item).and_then(|i| i.description.clone());
            (m.item.clone(), description.map_or_else(|| m.item.clone(), |d| format!("{d} ({})", m.item)))
        })
        .collect();
    list.sort_by_key(|(_, label)| !label.to_ascii_uppercase().starts_with("WAN"));
    list
}

fn chart_specs(host: &HostSummary) -> Vec<ChartSpec> {
    let id = host.info.id.as_str();
    let mut cpu = ChartSpec::new(id, "CPU", Unit::Percent).max(100.0).series("Total", key("cpu", "", "total"));
    if latest(host, "cpu", "", "iowait").is_some() {
        cpu = cpu.series("I/O wait", key("cpu", "", "iowait"));
    }
    let containers = |spec: ChartSpec, field: &str, share: f64| {
        if host.inventory.containers.is_empty() {
            return spec;
        }
        let spec = spec.split();
        let mut names: Vec<&str> = host.latest.iter().filter(|m| m.group == "docker" && m.field == field).map(|m| m.item.as_str()).collect();
        if names.is_empty() || !share.is_finite() {
            return spec;
        }
        names.sort_unstable();
        names
            .into_iter()
            .take(argus_model::MAX_SERIES - 2)
            .fold(spec.scaled("Containers", key("docker", "*", field), share), |spec, name| spec.detail(name, key("docker", name, field), share))
    };
    let cpu = containers(cpu, "cpu", 1.0 / f64::from(host.info.cores));
    let cpu = threshold(cpu, limit(host, "cpu", "", "total"), |v| format!("Total alert at {v}%"));
    let memory = ChartSpec::new(id, "Memory", Unit::Percent).max(100.0).series("Used", key("memory", "", "used")).series("Cache", key("memory", "", "cache"));
    let memory = containers(memory, "memory", 1_048_576.0 * 100.0 / host.info.memory_bytes as f64);
    let memory = threshold(memory, limit(host, "memory", "", "used"), |v| format!("Used alert at {v}%"));
    let load = ChartSpec::new(id, "Load", Unit::Load)
        .floor(1.0)
        .series("1 min", key("load", "", "1"))
        .series("5 min", key("load", "", "5"))
        .series("15 min", key("load", "", "15"));
    let mut specs = vec![cpu, memory, load];
    let sensors: Vec<&argus_model::Metric> = temperatures(host).into_iter().take(3).collect();
    if !sensors.is_empty() {
        let mut spec = ChartSpec::new(id, "Temperatures", Unit::Celsius);
        let mut seen: Vec<f64> = Vec::new();
        for sensor in &sensors {
            spec = spec.series(&sensor.item, sensor.key());
            if let Some(value) = limit(host, &sensor.group, &sensor.item, &sensor.field).filter(|v| !seen.contains(v)) {
                seen.push(value);
                let group = host.inventory.sensors.iter().find(|s| s.name == sensor.item).map_or(sensor.item.clone(), |s| s.group.clone());
                spec = spec.threshold(value, format!("{group} alert at {value} °C"));
            }
        }
        specs.push(spec);
    }
    for (name, label) in interfaces(host) {
        specs.push(ChartSpec::new(id, &format!("Network {label}"), Unit::Rate).series("In", key("net", &name, "rx")).series("Out", key("net", &name, "tx")));
    }
    for reading in &host.inventory.readings {
        let unit = match reading.unit.as_str() {
            "°C" => Unit::Celsius,
            "%" => Unit::Percent,
            _ => Unit::Plain,
        };
        specs.push(ChartSpec::new(id, &reading.label, unit).suffix(&reading.unit).series(&reading.label, key("file", &reading.item, &reading.field)));
    }
    specs
}

fn facts(host: &HostSummary, now: f64) -> Vec<(String, String)> {
    let info = &host.info;
    let uptime = info.uptime_s as f64 * 1_000.0 + (now - host.last_seen as f64).clamp(0.0, 60_000.0);
    let mut list = vec![
        ("Platform".to_string(), platform(info)),
        ("Kernel".to_string(), info.kernel.clone()),
        ("Hardware".to_string(), format!("{} cores, {} RAM", info.cores, format::memory(info.memory_bytes as f64 / 1_048_576.0))),
        ("Uptime".to_string(), format::duration(uptime)),
        ("Agent".to_string(), format!("{} {}", format::capitalize(&info.agent), info.version)),
        ("Alerts from".to_string(), format::capitalize(&format!("{} node", host.owner))),
    ];
    for raid in &host.inventory.raid {
        list.push((format!("RAID {}", raid.name), format!("{}, {} {}", raid.level, raid.state, raid.devices)));
    }
    for disk in &host.inventory.smart {
        let mut text = if disk.passed { "Passed".to_string() } else { "Failing".to_string() };
        if let Some(used) = disk.percent_used {
            text.push_str(&format!(", {used:.0}% used"));
        }
        list.push((format!("SMART {}", disk.device), text));
    }
    if let Some(units) = &host.inventory.failed_units {
        list.push(("Failed units".to_string(), if units.is_empty() { "None".to_string() } else { units.join(", ") }));
    }
    if let Some(reboot) = host.inventory.reboot_required {
        list.push(("Reboot required".to_string(), if reboot { "Yes".to_string() } else { "No".to_string() }));
    }
    list.retain(|(_, value)| !value.trim().is_empty());
    list
}

#[component]
pub fn HostPage(host_id: String) -> impl IntoView {
    let store = use_store();
    let lookup = host_id.clone();
    let host = Memo::new(move |_| store.host(&lookup));
    let specs = Memo::new(move |_| host.with(|h| h.as_ref().map(chart_specs).unwrap_or_default()));
    let id = host_id.clone();
    let state = move || host.with(|h| h.as_ref().map(|h| h.state).unwrap_or_default());
    let seen = move || host.with(|h| h.as_ref().filter(|h| h.last_seen > 0).map(|h| report_status(h, store.clock.get()))).unwrap_or_default();
    let about = move || host.with(|h| h.as_ref().map(|h| platform(&h.info))).unwrap_or_default();
    let filesystems = move || {
        host.with(|h| {
            h.as_ref()
                .map(|h| {
                    h.inventory
                        .filesystems
                        .iter()
                        .map(|fs| {
                            let used = latest(h, "fs", &fs.mount, "used").unwrap_or_else(|| fs.used_bytes as f64 / fs.size_bytes.max(1) as f64 * 100.0);
                            let alert = limit(h, "fs", &fs.mount, "used").unwrap_or(f64::MAX);
                            let over = used >= alert;
                            view! {
                                <li>
                                    <div class="fs-top">
                                        <span class="mono">{fs.mount.clone()}</span>
                                        <span>{format::percent(used)}" "<span class="dim">{format!("of {}", format::gigabytes(fs.size_bytes as f64 / 1e9))}</span></span>
                                    </div>
                                    <span class=if over { "bar big warning" } else { "bar big" }>
                                        <i style=format!("width:{:.1}%", used.clamp(1.0, 100.0))></i>
                                    </span>
                                    {over.then(|| view! {
                                        <div class="fs-warn">
                                            <span class="ico" inner_html=icons::WARNING></span>
                                            {format!("Above the {alert}% limit")}
                                        </div>
                                    })}
                                </li>
                            }
                        })
                        .collect_view()
                })
                .into_iter()
                .collect_view()
        })
    };
    let fact_list = move || {
        host.with(|h| h.as_ref().map(|h| facts(h, store.clock.get())).unwrap_or_default())
            .into_iter()
            .map(|(name, value)| view! { <div><dt>{name}</dt><dd>{value}</dd></div> })
            .collect_view()
    };
    let containers = move || host.with(|h| h.as_ref().map(|h| h.inventory.containers.clone()).unwrap_or_default());
    let interfaces = move || {
        host.with(|h| {
            h.as_ref()
                .map(|h| {
                    h.inventory
                        .interfaces
                        .iter()
                        .map(|i| {
                            let rx = latest(h, "net", &i.name, "rx").map(format::rate).unwrap_or_default();
                            let tx = latest(h, "net", &i.name, "tx").map(format::rate).unwrap_or_default();
                            (i.description.clone().unwrap_or_else(|| i.name.clone()), i.name.clone(), rx, tx)
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        })
    };
    let checks = move || host.with(|h| h.as_ref().map(|h| h.checks.clone()).unwrap_or_default());
    let many_interfaces = move || interfaces().len() > 1;
    let waiting = move || host.with(|h| h.as_ref().is_some_and(|h| h.last_seen == 0));
    let scoped = StoredValue::new(host_id.clone());
    let alerting = move || store.alerts.with(|list| list.iter().any(|a| scoped.with_value(|id| a.host == *id)));

    view! {
        <div class="detail-head">
            <div>
                <h2>{id.clone()}</h2>
                <div class="detail-sub">
                    {move || view! { <Pill severity=state()/> }}
                    <span>{about}</span>
                    <span class="dim">{seen}</span>
                </div>
            </div>
            <Show when=move || !waiting()>
                <div class="range">
                    {segmented(store.range, Range::OPTIONS, "Time range")}
                    {picker(store.range, Range::OPTIONS, "Time range")}
                </div>
            </Show>
        </div>
        <Show when=move || store.loaded() && waiting()>
            <p class="empty-note">"No report yet. Install the agent with its token from Settings, Agents."</p>
        </Show>
        <Show when=move || !waiting()>
        <Show when=alerting>
            <section>
                <AlertList host=scoped.get_value()/>
            </section>
        </Show>
        <div class="chart-grid">
            <For each=move || specs.get() key=|spec| format!("{spec:?}") children=|spec| view! { <Chart spec=spec/> }/>
        </div>
        <div class="two">
            <section>
                <div class="sec-head"><h2>"Filesystems"</h2></div>
                <ul class="fs">{filesystems}</ul>
            </section>
            <section>
                <div class="sec-head"><h2>"System"</h2></div>
                <dl class="facts">{fact_list}</dl>
            </section>
        </div>
        <Show when=move || !checks().is_empty()>
            <section>
                <div class="sec-head"><h2>"Services"</h2></div>
                <div class="tbl-wrap stack">
                    <table>
                        <thead><tr><th>"Status"</th><th>"Service"</th><th>"Type"</th><th>"Result"</th><th class="num">"Latency"</th></tr></thead>
                        <tbody>
                            {move || checks().into_iter().map(|c| service_row(check_severity(&c), c, None, None)).collect_view()}
                        </tbody>
                    </table>
                </div>
            </section>
        </Show>
        <Show when=move || !containers().is_empty()>
            <section>
                <div class="sec-head"><h2>"Containers"</h2></div>
                <div class="tbl-wrap stack">
                    <table>
                        <thead>
                            <tr><th>"State"</th><th>"Container"</th><th class="num hide-sm">"CPU"</th><th class="num">"Memory"</th><th class="num hide-sm">"Restarts"</th><th>"Status"</th></tr>
                        </thead>
                        <tbody>
                            {move || containers().into_iter().map(|c| {
                                let (severity, text) = container_state(&c);
                                view! {
                                    <tr>
                                        <td class="status"><Pill severity=severity text=text/></td>
                                        <td class="mono">{c.name.clone()}</td>
                                        <td class="num hide-sm">{format!("{:.1}%", c.cpu)}</td>
                                        <td class="num">{if c.memory_bytes == 0 && c.state == "running" { "n/a".to_string() } else { format::memory(c.memory_bytes as f64 / 1_048_576.0) }}</td>
                                        <td class="num hide-sm">{c.restarts.to_string()}</td>
                                        <td class="dim">{c.status.clone()}</td>
                                    </tr>
                                }
                            }).collect_view()}
                        </tbody>
                    </table>
                </div>
            </section>
        </Show>
        <Show when=many_interfaces>
            <section>
                <div class="sec-head"><h2>"Interfaces"</h2></div>
                <div class="tbl-wrap">
                    <table>
                        <thead><tr><th>"Interface"</th><th class="num">"In"</th><th class="num">"Out"</th></tr></thead>
                        <tbody>
                            {move || interfaces().into_iter().map(|(label, name, rx, tx)| view! {
                                <tr>
                                    <td>{label.clone()}{(label != name).then(|| view! { <span class="sub mono">{name.clone()}</span> })}</td>
                                    <td class="num">{rx}</td>
                                    <td class="num">{tx}</td>
                                </tr>
                            }).collect_view()}
                        </tbody>
                    </table>
                </div>
            </section>
        </Show>
        </Show>
    }
}

fn container_state(container: &argus_model::Container) -> (Severity, String) {
    match container.state.as_str() {
        "running" => (Severity::Ok, "Running".into()),
        "paused" | "restarting" | "dead" => (Severity::Warning, format::capitalize(&container.state)),
        state => (Severity::Muted, format::capitalize(state)),
    }
}
