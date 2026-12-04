//! Clients of an embedded host, served in process.
use grapt_api::{AuthenticatedApiService, LocalHost};
use grapt_cli::{ApiClient, CliLimits, ExitClass, HostFailure};
use grapt_client_transport::http::BasicCredential;
use grapt_product::embed::EmbeddedHost;

/// The credential a client of `host` presents.
pub(crate) fn credential(host: &EmbeddedHost) -> Result<BasicCredential, HostFailure> {
    let credential = host.credential();
    BasicCredential::new(credential.username(), credential.secret()).map_err(|error| HostFailure {
        class: ExitClass::Authentication,
        message: format!("embedded host credential is unusable: {error}; restart to mint another"),
    })
}

/// A client of a host's `service` served in process on the caller's runtime.
pub(crate) fn client(
    service: &AuthenticatedApiService,
    credential: BasicCredential,
) -> Result<ApiClient, HostFailure> {
    let runtime = tokio::runtime::Handle::try_current().map_err(|_| HostFailure {
        class: ExitClass::Child,
        message: "an in-process client needs the command line's runtime".to_owned(),
    })?;
    let local = LocalHost::on(service.clone(), runtime);
    ApiClient::in_process(local, credential, CliLimits::production()).map_err(|error| HostFailure {
        class: error.exit_class(),
        message: error.to_string(),
    })
}
