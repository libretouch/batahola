//! The sources this plugin offers. The daemon is always told all of them, so
//! the radio and the renderer have to share the list.

use batahola_ipc::SourceDescriptor;
use batahola_plugin::PluginContext;
use tokio::sync::Mutex;

#[derive(Debug)]
pub struct Sources {
    /// Locked while the daemon is told, so that it hears of changes in order.
    list: Mutex<List>,
}

#[derive(Debug)]
struct List {
    radio: SourceDescriptor,
    /// Offered once there is a media server, or something has been sent.
    renderer: Option<SourceDescriptor>,
}

impl List {
    fn all(&self) -> Vec<SourceDescriptor> {
        std::iter::once(&self.radio)
            .chain(&self.renderer)
            .cloned()
            .collect()
    }
}

impl Sources {
    pub fn new(radio: SourceDescriptor) -> Self {
        Self {
            list: Mutex::new(List {
                radio,
                renderer: None,
            }),
        }
    }

    pub async fn all(&self) -> Vec<SourceDescriptor> {
        self.list.lock().await.all()
    }

    pub async fn set_radio(
        &self,
        context: &PluginContext,
        radio: SourceDescriptor,
    ) -> Result<(), zbus::Error> {
        let mut list = self.list.lock().await;
        list.radio = radio;
        context.update_sources(&list.all()).await
    }

    /// Offer the renderer as `renderer`, unless it is offered already.
    pub async fn offer_renderer(
        &self,
        context: &PluginContext,
        renderer: SourceDescriptor,
    ) -> Result<(), zbus::Error> {
        let mut list = self.list.lock().await;
        if list.renderer.is_some() {
            return Ok(());
        }
        list.renderer = Some(renderer);
        context.update_sources(&list.all()).await
    }

    pub async fn set_renderer(
        &self,
        context: &PluginContext,
        renderer: SourceDescriptor,
    ) -> Result<(), zbus::Error> {
        let mut list = self.list.lock().await;
        list.renderer = Some(renderer);
        context.update_sources(&list.all()).await
    }
}
