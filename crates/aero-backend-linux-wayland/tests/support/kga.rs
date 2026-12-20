//! Private-bus registrar shared by bridge interleaving and integration tests.
use super::{KGLOBALACCEL_COMPONENT, KGLOBALACCEL_PATH, KGlobalAccelKeySeqList, PrivateDbus};
use std::sync::{Arc, Mutex};
use zbus::{interface, object_server::SignalEmitter, zvariant::ObjectPath};

#[derive(Default)]
pub(super) struct MockKgaState {
    pub(super) pause_registration: Option<Arc<tokio::sync::Notify>>,
    pub(super) registered_actions: Vec<String>,
    pub(super) set_calls: Vec<(String, KGlobalAccelKeySeqList, u32)>,
    pub(super) unregistered: Vec<(String, String)>,
    pub(super) cleanup_calls: u32,
}

pub(super) struct MockKGlobalAccelRoot {
    pub(super) state: Arc<Mutex<MockKgaState>>,
}

#[interface(name = "org.kde.KGlobalAccel")]
#[allow(clippy::unused_self, clippy::needless_pass_by_value)]
impl MockKGlobalAccelRoot {
    #[zbus(name = "getComponent")]
    fn get_component(&self, component: &str) -> ObjectPath<'static> {
        assert_eq!(component, KGLOBALACCEL_COMPONENT);
        ObjectPath::from_static_str_unchecked("/component/aerospace_rs")
    }

    #[zbus(name = "doRegister")]
    async fn do_register(&self, action_id: Vec<String>) {
        let gate = self.state.lock().unwrap().pause_registration.take();
        if let Some(gate) = gate {
            gate.notified().await;
        }
        if let Some(unique) = action_id.get(1) {
            self.state
                .lock()
                .unwrap()
                .registered_actions
                .push(unique.clone());
        }
    }

    #[zbus(name = "setShortcutKeys")]
    fn set_shortcut_keys(
        &self,
        action_id: Vec<String>,
        keys: KGlobalAccelKeySeqList,
        flags: u32,
    ) -> KGlobalAccelKeySeqList {
        let unique = action_id.get(1).cloned().unwrap_or_default();
        self.state
            .lock()
            .unwrap()
            .set_calls
            .push((unique.clone(), keys.clone(), flags));
        // Simulate a conflict on binding id 2 by returning an empty applied sequence!
        if unique.ends_with("-id-2") {
            Vec::new()
        } else {
            keys
        }
    }

    #[zbus(name = "unregister")]
    fn unregister(&self, component: &str, unique_name: &str) -> bool {
        let mut st = self.state.lock().unwrap();
        st.unregistered
            .push((component.to_owned(), unique_name.to_owned()));
        st.registered_actions.retain(|a| a != unique_name);
        true
    }
}

pub(super) struct MockKGlobalAccelComponent {
    pub(super) state: Arc<Mutex<MockKgaState>>,
}

#[interface(name = "org.kde.kglobalaccel.Component")]
impl MockKGlobalAccelComponent {
    #[zbus(name = "shortcutNames")]
    fn shortcut_names(&self) -> Vec<String> {
        self.state.lock().unwrap().registered_actions.clone()
    }

    #[zbus(name = "cleanUp")]
    fn clean_up(&self) -> bool {
        let mut g = self.state.lock().unwrap();
        g.cleanup_calls += 1;
        g.registered_actions.clear();
        true
    }

    #[zbus(signal, name = "globalShortcutPressed")]
    pub(super) async fn global_shortcut_pressed(
        emitter: &SignalEmitter<'_>,
        component_unique: &str,
        action_unique: &str,
        timestamp: i64,
    ) -> zbus::Result<()>;
}

pub(super) async fn serve_kglobalaccel(
    bus: &PrivateDbus,
    state: Arc<Mutex<MockKgaState>>,
) -> zbus::Connection {
    let kga = bus.connect().await;
    kga.object_server()
        .at(
            KGLOBALACCEL_PATH,
            MockKGlobalAccelRoot {
                state: state.clone(),
            },
        )
        .await
        .unwrap();
    kga.object_server()
        .at(
            "/component/aerospace_rs",
            MockKGlobalAccelComponent { state },
        )
        .await
        .unwrap();
    kga.request_name("org.kde.kglobalaccel").await.unwrap();
    kga
}
