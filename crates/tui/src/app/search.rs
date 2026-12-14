//! One search index per finder snapshot. Edits share the index, but each
//! has its own reply channel so late results cannot replace newer ones.

use super::{App, model::TreeItem, runtime::Msg};
use crate::finder::{Candidate, rank};
use agent_mux_core::host::HostId;
use std::sync::mpsc;

pub(super) type Row = Candidate<(Option<HostId>, TreeItem)>;

#[derive(Default)]
pub(super) struct Search {
    rows: Vec<Row>,
    reset_cursor: bool,
    worker: Option<mpsc::Sender<Request>>,
    pending: Option<mpsc::Receiver<(String, Vec<TreeItem>)>>,
    pub displayed: String,
}

struct Request {
    host: Option<HostId>,
    query: String,
    reply: mpsc::Sender<(String, Vec<TreeItem>)>,
}

fn matches(rows: &[Row], host: Option<HostId>, query: &str) -> Vec<TreeItem> {
    let rows = rows
        .iter()
        .filter(|row| host.is_none() || row.key.0 == host);
    let ranked = rank(query, rows);
    let mut items = Vec::with_capacity(ranked.len() + 1);
    for (_, item) in ranked {
        if matches!(item, TreeItem::Pane(_))
            && items
                .last()
                .is_some_and(|last| !matches!(last, TreeItem::Pane(_)))
        {
            items.push(TreeItem::AgentsDivider);
        }
        items.push(item.clone());
    }
    items
}

impl Search {
    fn new(app: &App) -> Self {
        let build = app.candidates();
        let size: usize = app
            .places
            .values()
            .map(|p| p.recent.len() + p.found.len())
            .sum();
        let Some(wake) = app.search_tx.clone().filter(|_| size >= 512) else {
            return Self {
                rows: build(),
                ..Self::default()
            };
        };
        let (send, receive) = mpsc::channel::<Request>();
        std::thread::spawn(move || {
            let rows = build();
            while let Ok(mut request) = receive.recv() {
                for newer in receive.try_iter() {
                    request = newer;
                }
                let items = matches(&rows, request.host, &request.query);
                if request.reply.send((request.query, items)).is_ok() {
                    let _ = wake.send(Msg::SearchReady);
                }
            }
        });
        Self {
            worker: Some(send),
            ..Self::default()
        }
    }
}

impl App {
    pub(super) fn rebuild_search(&mut self) {
        let mut search = Search::new(self);
        let finder = self.finder.as_mut().unwrap();
        search.reset_cursor = finder.search.reset_cursor;
        search.displayed = std::mem::take(&mut finder.search.displayed);
        finder.search = search;
        self.request_search();
    }

    pub(super) fn edit_search(&mut self) {
        self.finder.as_mut().unwrap().search.reset_cursor = true;
        self.request_search();
    }

    fn request_search(&mut self) {
        let (host, query) = self.host_filter(&self.finder.as_ref().unwrap().query);
        let query = query.to_owned();
        let search = &mut self.finder.as_mut().unwrap().search;
        if let Some(worker) = &search.worker {
            let (reply, result) = mpsc::channel();
            search.pending = Some(result);
            worker
                .send(Request { host, query, reply })
                .expect("finder worker stopped");
        } else {
            self.items = matches(&search.rows, host, &query);
            search.displayed = query;
            if std::mem::take(&mut search.reset_cursor) {
                self.cursor = 0;
                self.preview_gen += 1;
            }
        }
    }

    pub(super) fn finish_search(&mut self, wait: bool) -> bool {
        let Some(finder) = self.finder.as_mut() else {
            return false;
        };
        let search = &mut finder.search;
        let Some(result) = &search.pending else {
            return false;
        };
        let ready = if wait {
            result.recv().ok()
        } else {
            result.try_recv().ok()
        };
        let Some((query, items)) = ready else {
            return false;
        };
        search.pending = None;
        search.displayed = query;
        let reset = std::mem::take(&mut search.reset_cursor);
        let selected = self.items.get(self.cursor).cloned();
        self.items = items;
        self.cursor = if reset {
            0
        } else {
            selected
                .as_ref()
                .and_then(|item| self.items.iter().position(|row| row == item))
                .unwrap_or(0)
        };
        if reset || self.items.get(self.cursor) != selected.as_ref() {
            self.preview_gen += 1;
        }
        true
    }
}
