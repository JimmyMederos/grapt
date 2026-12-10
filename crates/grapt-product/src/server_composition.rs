//! Application ports and service-owned execution custody.
use std::sync::Arc;

use grapt_api::{ApplicationPort, CaptureApplicationPort, DogfoodEventHub};

mod driver;
pub(crate) use driver::ServiceDriver;

pub(crate) struct ServerComposition {
    pub(crate) ports: Arc<grapt_api::wire::ApplicationSlot>,
    pub(crate) integrations: Option<Arc<dyn grapt_api::wire::IntegrationApplicationPort>>,
    pub(crate) installer: Option<Arc<dyn grapt_api::wire::ClaudePluginApplicationPort>>,
    pub(crate) hub: Arc<DogfoodEventHub>,
    pub(crate) driver: Option<ServiceDriver>,
}

impl ServerComposition {
    pub(crate) fn ready(
        application: Arc<dyn ApplicationPort>,
        capture: Arc<dyn CaptureApplicationPort>,
        hub: Arc<DogfoodEventHub>,
        driver: Option<crate::dogfood::prompt_driver::PromptDriver>,
    ) -> Self {
        Self {
            ports: Arc::new(grapt_api::wire::ApplicationSlot::ready(
                application,
                capture,
            )),
            integrations: None,
            installer: None,
            hub,
            driver: driver.map(ServiceDriver::Ready),
        }
    }
}
