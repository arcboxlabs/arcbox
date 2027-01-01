//! Template catalog client: build, publish, resolve, list, and delete
//! named, versioned sandbox templates.

use std::collections::BTreeMap;
use std::time::Duration;

use arcbox_connect::sandbox_v1 as pb;
use arcbox_connect::sandbox_v1::TemplateServiceClient;
use connectrpc::client::SharedHttp2Connection;

use crate::client::ClientContext;
use crate::error::{Error, ErrorKind, Result};
use crate::sandbox::ArcBox;
use crate::types::{
    NetworkMode, NetworkSpec, TemplateInfo, seconds_to_wire, template_info_from_wire,
};

type TemplateClient = TemplateServiceClient<SharedHttp2Connection>;

/// What to build a template's rootfs from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TemplateSource {
    /// A local Docker image reference, converted in-guest.
    Docker(String),
    /// Inline Dockerfile content, built in-guest.
    Dockerfile(String),
    /// Promote an existing checkpoint snapshot ID into a warm template.
    Snapshot(String),
}

/// Readiness probe run inside a sandbox after boot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadyProbe {
    /// Ready when something inside the sandbox listens on this TCP port.
    Port {
        port: u16,
        timeout: Option<Duration>,
    },
    /// Ready when this command exits 0.
    Command {
        cmd: Vec<String>,
        timeout: Option<Duration>,
    },
}

/// Default configuration a template applies to sandboxes created from it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TemplateDefaults {
    pub vcpus: Option<u32>,
    pub memory_mib: Option<u64>,
    pub cmd: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub exposed_ports: Vec<u16>,
    pub ready_probe: Option<ReadyProbe>,
    /// Default network mode (`Some(false)` disables networking).
    pub network: Option<bool>,
    /// Host loopback TCP/UDP ports (`1..=65535`) reachable via the virtual gateway.
    pub allow_host_ports: Vec<u16>,
    /// Allow unrestricted egress to the host loopback via the virtual gateway.
    pub allow_host: bool,
    /// Allow egress to private, link-local, and local-network address ranges.
    pub allow_local_network: bool,
}

impl TemplateDefaults {
    /// Apply a complete [`NetworkSpec`] to these template defaults.
    #[must_use]
    pub fn with_network_spec(mut self, spec: NetworkSpec) -> Self {
        self.network = spec.mode.map(|mode| mode == NetworkMode::Enabled);
        self.allow_host_ports = spec.allow_host_ports;
        self.allow_host = spec.allow_host;
        self.allow_local_network = spec.allow_local_network;
        self
    }

    pub(crate) fn to_wire(&self, operation: &'static str) -> Result<Option<pb::TemplateDefaults>> {
        let mode = self.network.map(|enabled| {
            if enabled {
                NetworkMode::Enabled
            } else {
                NetworkMode::None
            }
        });
        let wire_network = NetworkSpec {
            mode,
            allow_host_ports: self.allow_host_ports.clone(),
            allow_host: self.allow_host,
            allow_local_network: self.allow_local_network,
        }
        .to_wire(operation)?;

        if self.exposed_ports.contains(&0) {
            return Err(Error::new(
                ErrorKind::InvalidArgument,
                "exposed_ports entries must be between 1 and 65535",
                operation,
            ));
        }

        let ready_probe = match &self.ready_probe {
            None => None,
            Some(ReadyProbe::Port { port, timeout }) => {
                if *port == 0 {
                    return Err(Error::new(
                        ErrorKind::InvalidArgument,
                        "ready_probe port must be between 1 and 65535",
                        operation,
                    ));
                }
                Some(pb::ReadyProbe {
                    timeout_seconds: seconds_to_wire(*timeout),
                    probe: Some(pb::ready_probe::Probe::Port(u32::from(*port))),
                    ..Default::default()
                })
            }
            Some(ReadyProbe::Command { cmd, timeout }) => {
                if cmd.is_empty() {
                    return Err(Error::new(
                        ErrorKind::InvalidArgument,
                        "ready_probe command must not be empty",
                        operation,
                    ));
                }
                let probe = pb::CommandProbe {
                    cmd: cmd.clone(),
                    ..Default::default()
                };
                Some(pb::ReadyProbe {
                    timeout_seconds: seconds_to_wire(*timeout),
                    probe: Some(pb::ready_probe::Probe::Command(Box::new(probe))),
                    ..Default::default()
                })
            }
        };

        let has_limits = self.vcpus.is_some() || self.memory_mib.is_some();
        if !has_limits
            && self.cmd.is_empty()
            && self.env.is_empty()
            && self.exposed_ports.is_empty()
            && ready_probe.is_none()
            && wire_network.is_none()
        {
            return Ok(None);
        }

        let limits = has_limits.then(|| pb::ResourceLimits {
            vcpus: self.vcpus.unwrap_or(0),
            memory_mib: self.memory_mib.unwrap_or(0),
            ..Default::default()
        });

        Ok(Some(pb::TemplateDefaults {
            limits: limits.into(),
            cmd: self.cmd.clone(),
            env: self.env.clone().into_iter().collect(),
            exposed_ports: self.exposed_ports.iter().copied().map(u32::from).collect(),
            ready_probe: ready_probe.into(),
            network: wire_network.into(),
            ..Default::default()
        }))
    }
}

/// Options for [`ArcBox::build_template`].
#[derive(Debug, Clone, Default)]
pub struct BuildTemplateOptions {
    pub defaults: TemplateDefaults,
    pub labels: BTreeMap<String, String>,
    /// Boot the built rootfs once and checkpoint at READY for sub-second starts.
    pub prewarm: bool,
}

/// Options for [`ArcBox::list_templates`].
#[derive(Debug, Clone, Default)]
pub struct ListTemplatesOptions {
    /// Keep only templates carrying all of these labels.
    pub labels: BTreeMap<String, String>,
}

/// A handle to a catalog template version or draft.
#[derive(Clone)]
pub struct Template {
    ctx: ClientContext,
    info: TemplateInfo,
}

impl Template {
    fn attached(ctx: ClientContext, info: TemplateInfo) -> Self {
        Self { ctx, info }
    }

    fn client(&self) -> TemplateClient {
        TemplateServiceClient::new(self.ctx.transport.clone(), self.ctx.config.clone())
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.info.name
    }

    #[must_use]
    pub fn version(&self) -> &str {
        &self.info.version
    }

    #[must_use]
    pub fn digest(&self) -> &str {
        &self.info.digest
    }

    #[must_use]
    pub fn info(&self) -> &TemplateInfo {
        &self.info
    }

    /// The `name[:version]` reference this handle addresses.
    #[must_use]
    pub fn reference(&self) -> String {
        if self.info.version.is_empty() {
            self.info.name.clone()
        } else {
            format!("{}:{}", self.info.name, self.info.version)
        }
    }

    /// Freeze the current draft as immutable `version` and return the published handle.
    pub async fn publish(&self, version: &str) -> Result<Self> {
        let proto = self
            .client()
            .publish(pb::PublishTemplateRequest {
                name: self.info.name.clone(),
                version: version.to_owned(),
                ..Default::default()
            })
            .await
            .map_err(|error| Error::from_connect(error, "templates.publish"))?
            .into_owned();
        Ok(Self::attached(
            self.ctx.clone(),
            template_info_from_wire(proto),
        ))
    }

    /// Delete this exact template version (or the whole template for a draft).
    pub async fn delete(&self) -> Result<()> {
        self.client()
            .delete(pb::DeleteTemplateRequest {
                reference: self.reference(),
                ..Default::default()
            })
            .await
            .map_err(|error| Error::from_connect(error, "templates.delete"))?;
        Ok(())
    }
}

impl std::fmt::Debug for Template {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Template")
            .field("name", &self.info.name)
            .field("version", &self.info.version)
            .finish_non_exhaustive()
    }
}

impl ArcBox {
    fn templates_client(&self) -> TemplateClient {
        TemplateServiceClient::new(self.ctx().transport.clone(), self.ctx().config.clone())
    }

    /// Build a template from `source` and register it as the catalog draft.
    pub async fn build_template(
        &self,
        name: &str,
        source: TemplateSource,
        options: BuildTemplateOptions,
    ) -> Result<Template> {
        let defaults = options.defaults.to_wire("templates.build")?;
        let wire_source = match source {
            TemplateSource::Docker(image) => pb::build_template_request::Source::DockerRef(image),
            TemplateSource::Dockerfile(contents) => {
                pb::build_template_request::Source::Dockerfile(contents)
            }
            TemplateSource::Snapshot(id) => pb::build_template_request::Source::SnapshotId(id),
        };
        let proto = self
            .templates_client()
            .build(pb::BuildTemplateRequest {
                name: name.to_owned(),
                source: Some(wire_source),
                defaults: defaults.into(),
                labels: options.labels.into_iter().collect(),
                prewarm: options.prewarm,
                ..Default::default()
            })
            .await
            .map_err(|error| Error::from_connect(error, "templates.build"))?
            .into_owned();
        Ok(Template::attached(
            self.ctx().clone(),
            template_info_from_wire(proto),
        ))
    }

    /// Resolve a `name[:version]` template reference.
    pub async fn get_template(&self, reference: &str) -> Result<Template> {
        let proto = self
            .templates_client()
            .get(pb::GetTemplateRequest {
                reference: reference.to_owned(),
                ..Default::default()
            })
            .await
            .map_err(|error| Error::from_connect(error, "templates.get"))?
            .into_owned();
        Ok(Template::attached(
            self.ctx().clone(),
            template_info_from_wire(proto),
        ))
    }

    /// List catalog templates, auto-paginating server-side pages.
    pub async fn list_templates(&self, options: ListTemplatesOptions) -> Result<Vec<TemplateInfo>> {
        let client = self.templates_client();
        let mut rows = Vec::new();
        let mut page_token = String::new();
        loop {
            let page = client
                .list(pb::ListTemplatesRequest {
                    labels: options.labels.clone().into_iter().collect(),
                    page_token,
                    ..Default::default()
                })
                .await
                .map_err(|error| Error::from_connect(error, "templates.list"))?
                .into_owned();
            rows.extend(page.templates.into_iter().map(template_info_from_wire));
            page_token = page.next_page_token;
            if page_token.is_empty() {
                return Ok(rows);
            }
        }
    }

    /// Delete a template version (`name:version`) or whole template (`name`).
    pub async fn delete_template(&self, reference: &str) -> Result<()> {
        self.templates_client()
            .delete(pb::DeleteTemplateRequest {
                reference: reference.to_owned(),
                ..Default::default()
            })
            .await
            .map_err(|error| Error::from_connect(error, "templates.delete"))?;
        Ok(())
    }
}
