//! agent-mux: the sidebar, the daemon, and the commands for scripts,
//! terminals and tmux hooks, in one executable.

mod commands;

use agent_mux_config::Config;
use agent_mux_core::host::Host;
use agent_mux_core::{daemon, ipc, mux};
use agent_mux_daemon::scan;
use agent_mux_portal as portal;
use anyhow::{Result, bail};

#[global_allocator]
static ALLOC: smelt_perf::alloc::Counting = smelt_perf::alloc::Counting::new(std::alloc::System);

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    // The daemon and the link other machines run over SSH need only a tmux
    // server, not a tmux client.
    match args.as_slice() {
        ["--daemon-info"] => {
            daemon::initialize()?;
            println!("{}", serde_json::to_string(daemon::build_info())?);
            Ok(())
        }
        ["watch"] => {
            daemon::initialize()?;
            agent_mux_daemon::run()
        }
        // Run by tmux hooks; without a daemon, nothing waits for the news.
        ["refresh"] => {
            let _ = ipc::refresh(&Host::local());
            Ok(())
        }
        // The far end of another machine's link to this one.
        ["serve"] => mux::serve(),
        ["open"] => commands::open("."),
        ["open", target] => commands::open(target),
        ["find", "--print"] => commands::print_places(),
        ["move", pane, dir] => commands::move_pane(pane, dir),
        ["attach"] => commands::attach(),
        ["setup"] => {
            print!("{}", commands::SETUP);
            Ok(())
        }
        ["last"] => commands::last(),
        ["portal", name, session] => {
            let path = Config::path();
            let modified = || {
                std::fs::metadata(path.as_ref()?)
                    .and_then(|meta| meta.modified())
                    .ok()
            };
            let mut last_modified = modified();
            let load_host = || -> Result<Host> {
                let host = Config::load()?
                    .hosts()
                    .into_iter()
                    .find(|host| !host.is_local() && host.name == *name);
                host.ok_or_else(|| anyhow::anyhow!("no host {name} in the config"))
            };
            let host = load_host()?;
            let mut transport = host.transport;
            portal::run(host, session, || {
                let current = modified();
                if current != last_modified {
                    last_modified = current;
                    if let Ok(host) = load_host() {
                        transport = host.transport;
                    }
                }
                transport
            })
        }
        ["portal-attach", machine, session, terminal] => portal::attach(machine, session, terminal),
        ["portal-attach", machine, session] => portal::standby(machine, session),
        // Run by a tmux hook.
        ["portal-follow", client] => portal::follow(client, || Ok(Config::load()?.hosts())),
        ["--bench"] | ["--bench-cold"] => run_bench(1),
        ["--bench-loop"] => run_bench(10),
        [] | ["find"] => commands::sidebar(args == ["find"]),
        _ => {
            bail!(
                "usage: agent-mux [find [--print] | open [[host:]dir] | move <pane> <dir> | last | attach | setup | watch]"
            )
        }
    }
}

fn run_bench(iterations: usize) -> Result<()> {
    smelt_perf::alloc::enable();
    smelt_perf::perf::enable();
    smelt_perf::perf::clear();

    for _ in 0..iterations {
        let _g = smelt_perf::perf::begin("bench.iteration");
        let panes = {
            let _g = smelt_perf::perf::begin("bench.list_panes");
            scan::list_panes()?
        };
        smelt_perf::perf::record_value("bench.panes", panes.len() as u64);
        if let Some(pane) = panes.first() {
            let _g = smelt_perf::perf::begin("bench.preview_capture");
            let content = scan::capture_pane(&pane.pane_id, 50)?;
            smelt_perf::perf::record_value("bench.preview_bytes", content.len() as u64);
        }
    }

    smelt_perf::perf::print_summary();
    let alloc = smelt_perf::alloc::snapshot();
    eprintln!(
        "allocs={} reallocs={} bytes={} peak={}",
        alloc.allocs, alloc.reallocs, alloc.bytes_allocated, alloc.peak_bytes
    );
    Ok(())
}
