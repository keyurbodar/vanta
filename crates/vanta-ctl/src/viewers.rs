use crate::ControlPlane;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use tokio::runtime::Handle;
use tokio::sync::watch;

pub(crate) struct ViewerGroup {
    cut: watch::Sender<bool>,
    writable: AtomicU32,
}

pub(crate) type ViewerGroups = Mutex<HashMap<String, Arc<ViewerGroup>>>;

pub(crate) struct ViewerSlot {
    pub(crate) ctl: Arc<ControlPlane>,
    pub(crate) session_id: String,
    group: Arc<ViewerGroup>,
    pub(crate) writable: bool,
}

impl ViewerSlot {
    pub(crate) async fn cut(&self) {
        let _ = self.group.cut.subscribe().wait_for(|cut| *cut).await;
    }
}

impl Drop for ViewerSlot {
    fn drop(&mut self) {
        let was_last_writable =
            self.writable && self.group.writable.fetch_sub(1, Ordering::AcqRel) == 1;
        {
            let mut groups = self.ctl.viewers.lock();
            let current = groups.get(&self.session_id);

            if !current.is_some_and(|group| Arc::ptr_eq(group, &self.group)) {
                return;
            }

            if Arc::strong_count(&self.group) == 2 {
                groups.remove(&self.session_id);
            }
        }
        if was_last_writable && let Ok(runtime) = Handle::try_current() {
            let ctl = self.ctl.clone();
            let id = self.session_id.clone();
            runtime.spawn(async move {
                if let Err(error) = ctl.release_after_viewers(&id).await {
                    tracing::warn!(session = id, %error, "control not given back");
                }
            });
        }
    }
}

impl ControlPlane {
    pub(crate) fn join_viewers(self: &Arc<Self>, session_id: &str, writable: bool) -> ViewerSlot {
        let mut groups = self.viewers.lock();
        let group = groups.entry(session_id.to_owned()).or_insert_with(|| {
            Arc::new(ViewerGroup {
                cut: watch::Sender::new(false),
                writable: AtomicU32::new(0),
            })
        });
        if writable {
            group.writable.fetch_add(1, Ordering::AcqRel);
        }
        ViewerSlot {
            ctl: self.clone(),
            session_id: session_id.to_owned(),
            group: group.clone(),
            writable,
        }
    }

    pub(crate) fn has_writable_viewer(&self, session_id: &str) -> bool {
        let groups = self.viewers.lock();
        groups
            .get(session_id)
            .is_some_and(|group| group.writable.load(Ordering::Acquire) > 0)
    }

    pub(crate) fn cut_viewers(&self, session_id: &str) {
        if let Some(group) = self.viewers.lock().remove(session_id) {
            group.cut.send_replace(true);
        }
    }
}
