//! The current daemon task owns the only sender. A superseded task cannot publish
//! into the next listener's channel, and an exited task cannot look ready.
use crate::deployment::config::{
    FlareDevices,
    flare_settings::{Runtime, State, View},
};
use std::sync::Mutex;
use tokio::sync::watch;

struct Listener {
    revision: String,
    names: watch::Receiver<Vec<String>>,
}
static CURRENT: Mutex<Option<Listener>> = Mutex::new(None);

pub(crate) fn starting(revision: String) -> watch::Sender<Vec<String>> {
    let (tx, names) = watch::channel(Vec::new());
    *CURRENT.lock().unwrap() = Some(Listener { revision, names });
    tx
}

pub(crate) fn with_runtime(mut view: View) -> View {
    view.runtime = Some(snapshot(&view, CURRENT.lock().unwrap().as_ref()));
    view
}

fn snapshot(view: &View, listener: Option<&Listener>) -> Runtime {
    let disabled =
        !view.enabled || matches!(&view.devices, FlareDevices::Include{names} if names.is_empty());
    let mut status = Runtime {
        state: State::Pending,
        active_revision: None,
        listening: vec![],
        missing: vec![],
    };
    let alive = listener.filter(|l| l.names.has_changed().is_ok());
    if let Some(l) = alive {
        status.listening = l.names.borrow().clone();
        if !status.listening.is_empty() {
            status.active_revision = Some(l.revision.clone());
        }
    }
    if alive.is_none() && disabled {
        status.state = State::Disabled;
    } else if listener.is_some_and(|l| l.revision == view.revision) {
        if alive.is_none() {
            status.state = State::Failed;
        } else if !status.listening.is_empty() {
            status.state = State::Running;
        }
        if status.state != State::Pending
            && let FlareDevices::Include { names } = &view.devices
        {
            status.missing = names
                .iter()
                .filter(|n| !status.listening.contains(n))
                .cloned()
                .collect();
            if status.state == State::Running && !status.missing.is_empty() {
                status.state = State::Partial;
            }
        }
    }
    status
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deployment::{config::FlareSection, layout};
    #[test]
    fn reports_only_bound_interfaces_and_detects_exit_and_replacement() {
        let work = crate::package::Work::new().unwrap();
        let _guard = layout::test_territory(&work.0.join("territory"));
        let mut view = View::from_section(FlareSection {
            devices: "eth0,eth1".parse().unwrap(),
            ..Default::default()
        });
        let (tx, names) = watch::channel(Vec::new());
        let listener = Listener {
            revision: view.revision.clone(),
            names,
        };
        let check = |v: &View| snapshot(v, Some(&listener));
        assert_eq!(check(&view).state, State::Pending);
        tx.send_replace(vec!["eth0".into()]);
        let partial = check(&view);
        assert_eq!(partial.state, State::Partial);
        assert_eq!(partial.missing, ["eth1"]);
        tx.send_replace(vec!["eth0".into(), "eth1".into()]);
        assert_eq!(check(&view).state, State::Running);
        view.revision.push('x');
        assert_eq!(check(&view).state, State::Pending);
        view.revision.pop();
        drop(tx);
        assert_eq!(check(&view).state, State::Failed);
        assert!(check(&view).listening.is_empty());
        view.enabled = false;
        assert_eq!(check(&view).state, State::Disabled);
    }
}
