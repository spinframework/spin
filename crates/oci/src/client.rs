//! Spin's client for distributing applications via OCI registries

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use docker_credential::DockerCredential;
use futures_util::future;
use futures_util::stream::{self, Stream, StreamExt, TryStreamExt};
use itertools::Itertools;
use oci_client::{
    Reference, RegistryOperation, client::ImageLayer, config::ConfigFile,
    manifest::OciImageManifest, secrets::RegistryAuth, token_cache::RegistryTokenType,
};
use reqwest::Url;
use spin_common::fs::{temp_file_beside, write_file_atomically_stream};
use spin_common::sha256::ContentDigest;
use spin_common::ui::quoted_path;
use spin_common::url::parse_file_url;
use spin_compose::ComponentSourceLoaderFs;
use spin_loader::FilesMountStrategy;
use spin_loader::cache::Cache;
use spin_locked_app::locked::{
    ContentPath, ContentRef, LockedApp, LockedComponent, LockedComponentDependency,
};
use tokio::fs;
use walkdir::WalkDir;

use crate::auth::AuthConfig;
use crate::validate;

// TODO: the media types for application, data and archive layer are not final
/// Media type for a layer representing a locked Spin application configuration
pub const SPIN_APPLICATION_MEDIA_TYPE: &str = "application/vnd.fermyon.spin.application.v1+config";
/// Media type for a layer representing a generic data file used by a Spin application
pub const DATA_MEDIATYPE: &str = "application/vnd.wasm.content.layer.v1+data";
/// Media type for a layer representing a compressed archive of one or more files used by a Spin application
pub const ARCHIVE_MEDIATYPE: &str = "application/vnd.wasm.content.bundle.v1.tar+gzip";
// Note: this will be updated with a canonical value once defined upstream
const WASM_LAYER_MEDIA_TYPE: &str = "application/vnd.wasm.content.layer.v1+wasm";
// Media type for a Wasm binary pushed by wkg
const WASM_LAYER_MEDIA_TYPE_WKG: &str = "application/wasm";

const CONFIG_FILE: &str = "config.json";
const LATEST_TAG: &str = "latest";
const MANIFEST_FILE: &str = "manifest.json";

/// Env var to force use of archive layers when publishing a Spin app
const SPIN_OCI_ARCHIVE_LAYERS_OPT: &str = "SPIN_OCI_ARCHIVE_LAYERS";

const MAX_PARALLEL_PULL: usize = 16;
/// Maximum layer count allowed per app, set in accordance to the lowest
/// known maximum per image in well-known OCI registry implementations.
/// (500 appears to be the limit for Elastic Container Registry)
const MAX_LAYER_COUNT: usize = 500;

/// Default maximum content size for inlining directly into config,
/// rather than pushing as a separate layer
const DEFAULT_CONTENT_REF_INLINE_MAX_SIZE: usize = 128;

/// Default token expiration when pushing/pulling an image to/from a registry.
/// This value is used by the underyling OCI client when the token expiration
/// is unspecified on a claim.
/// This essentially equates to a timeout for push/pull.
const DEFAULT_TOKEN_EXPIRATION_SECS: usize = 300;

/// Mode of assembly of a Spin application into an OCI image
#[derive(Copy, Clone)]
enum AssemblyMode {
    /// Assemble the application as one layer per component and one layer for
    /// every static asset included with a given component
    Simple,
    /// Assemble the application as one layer per component and one compressed
    /// archive layer containing all static assets included with a given component
    Archive,
}

/// Indicates whether to compose the components of a Spin application when pushing an image.
#[derive(Copy, Clone)]
pub enum ComposeMode {
    /// Compose components before pushing the image.
    All,
    /// Skip composing components before pushing the image.
    Skip,
}

/// Client for interacting with an OCI registry for Spin applications.
pub struct Client {
    /// Global cache for the metadata, Wasm modules, and static assets pulled from OCI registries.
    pub cache: Cache,
    /// Underlying OCI client.
    oci: oci_client::Client,
    /// Client options
    pub opts: ClientOpts,
}

#[derive(Clone)]
/// Options for configuring a Client
pub struct ClientOpts {
    /// Inline content into ContentRef iff < this size.
    pub content_ref_inline_max_size: usize,
}

/// Controls whether predefined annotations are generated when pushing an application.
/// If an explicit annotation has the same name as a predefined one, the explicit
/// one takes precedence.
#[derive(Debug, PartialEq)]
pub enum InferPredefinedAnnotations {
    /// Infer annotations for created, authors, version, name and description.
    All,
    /// Do not generate any annotations; use only explicitly supplied annotations.
    None,
}

impl Client {
    /// Create a new instance of an OCI client for distributing Spin applications.
    pub async fn new(insecure: bool, cache_root: Option<PathBuf>) -> Result<Self> {
        let client = oci_client::Client::new(Self::build_config(insecure));
        let cache = Cache::new(cache_root).await?;
        let opts = ClientOpts {
            content_ref_inline_max_size: DEFAULT_CONTENT_REF_INLINE_MAX_SIZE,
        };

        Ok(Self {
            oci: client,
            cache,
            opts,
        })
    }

    /// Push a Spin application to an OCI registry and return the digest (or None
    /// if the digest cannot be determined).
    pub async fn push(
        &mut self,
        manifest_path: &Path,
        profile: Option<&str>,
        reference: impl AsRef<str>,
        annotations: Option<BTreeMap<String, String>>,
        infer_annotations: InferPredefinedAnnotations,
        compose_mode: ComposeMode,
    ) -> Result<Option<String>> {
        let reference: Reference = reference
            .as_ref()
            .parse()
            .with_context(|| format!("cannot parse reference {}", reference.as_ref()))?;
        let auth = Self::auth(&reference).await?;
        let working_dir = tempfile::tempdir()?;

        // Create a locked application from the application manifest.
        // TODO: We don't need an extra copy here for each asset to prepare the application.
        // We should be able to use assets::collect instead when constructing the locked app.
        let locked = spin_loader::from_file(
            manifest_path,
            FilesMountStrategy::Copy(working_dir.path().into()),
            profile,
            None,
        )
        .await?;

        // Ensure that all Spin components specify valid wasm binaries for the `source`
        // field, each dependency, and each trigger dependency.
        for locked_component in &locked.components {
            validate::ensure_wasms(locked_component).await?;
        }

        self.push_locked_core(
            locked,
            auth,
            reference,
            annotations,
            infer_annotations,
            compose_mode,
        )
        .await
    }

    /// Push a Spin application to an OCI registry and return the digest (or None
    /// if the digest cannot be determined).
    pub async fn push_locked(
        &mut self,
        locked: LockedApp,
        reference: impl AsRef<str>,
        annotations: Option<BTreeMap<String, String>>,
        infer_annotations: InferPredefinedAnnotations,
        compose_mode: ComposeMode,
    ) -> Result<Option<String>> {
        let reference: Reference = reference
            .as_ref()
            .parse()
            .with_context(|| format!("cannot parse reference {}", reference.as_ref()))?;
        let auth = Self::auth(&reference).await?;

        self.push_locked_core(
            locked,
            auth,
            reference,
            annotations,
            infer_annotations,
            compose_mode,
        )
        .await
    }

    /// Push a Spin application to an OCI registry and return the digest (or None
    /// if the digest cannot be determined).
    async fn push_locked_core(
        &mut self,
        locked: LockedApp,
        auth: RegistryAuth,
        reference: Reference,
        annotations: Option<BTreeMap<String, String>>,
        infer_annotations: InferPredefinedAnnotations,
        compose_mode: ComposeMode,
    ) -> Result<Option<String>> {
        let mut locked_app = locked.clone();
        let mut layers = self
            .assemble_layers(&mut locked_app, AssemblyMode::Simple, compose_mode)
            .await
            .context("could not assemble layers for locked application")?;

        // If SPIN_OCI_ARCHIVE_LAYERS_OPT is set *or* if layer count exceeds MAX_LAYER_COUNT-1,
        // assemble archive layers instead. (An additional layer to represent the locked
        // application config is added.)
        if std::env::var(SPIN_OCI_ARCHIVE_LAYERS_OPT).is_ok() || layers.len() > MAX_LAYER_COUNT - 1
        {
            locked_app = locked.clone();
            layers = self
                .assemble_layers(&mut locked_app, AssemblyMode::Archive, compose_mode)
                .await
                .context("could not assemble archive layers for locked application")?;
        }

        let annotations = all_annotations(&locked_app, annotations, infer_annotations);

        // Push layer for locked spin application config
        let locked_config_layer = ImageLayer::new(
            serde_json::to_vec(&locked_app).context("could not serialize locked config")?,
            SPIN_APPLICATION_MEDIA_TYPE.to_string(),
            None,
        );
        let config_layer_digest = locked_config_layer.sha256_digest().clone();
        layers.push(locked_config_layer);

        let mut labels = HashMap::new();
        labels.insert(
            "com.fermyon.spin.lockedAppDigest".to_string(),
            config_layer_digest,
        );
        let cfg = oci_client::config::Config {
            labels: Some(labels),
            ..Default::default()
        };

        // Construct empty/default OCI config file. Data may be parsed according to
        // the expected config structure per the image spec, so we want to ensure it conforms.
        // (See https://github.com/opencontainers/image-spec/blob/main/config.md)
        // TODO: Explore adding data applicable to the Spin app being published.
        let oci_config_file = ConfigFile {
            architecture: oci_client::config::Architecture::Wasm,
            os: oci_client::config::Os::Other("Wasip1".to_string()),
            // We need to ensure that the image config for different content is updated.
            // Without referencing the digest of the locked application in the OCI image config,
            // all Spin applications would get the same image config digest, resulting in the same
            // image ID in container runtimes.
            config: Some(cfg),
            ..Default::default()
        };
        let oci_config =
            oci_client::client::Config::oci_v1_from_config_file(oci_config_file, None)?;
        let manifest = OciImageManifest::build(&layers, &oci_config, annotations);

        let response = self
            .oci
            .push(&reference, &layers, oci_config, &auth, Some(manifest))
            .await
            .map(|push_response| push_response.manifest_url)
            .context("cannot push Spin application")?;

        tracing::info!("Pushed {:?}", response);

        let digest = digest_from_url(&response);
        Ok(digest)
    }

    /// Assemble ImageLayers for a locked application using the provided
    /// AssemblyMode and return the resulting Vec<ImageLayer>.
    async fn assemble_layers(
        &mut self,
        locked: &mut LockedApp,
        assembly_mode: AssemblyMode,
        compose_mode: ComposeMode,
    ) -> Result<Vec<ImageLayer>> {
        let (mut layers, components) = match compose_mode {
            ComposeMode::All => {
                self.assemble_layers_composed(assembly_mode, locked.clone())
                    .await?
            }
            ComposeMode::Skip => {
                self.assemble_layers_uncomposed(assembly_mode, locked.clone())
                    .await?
            }
        };

        locked.components = components;
        locked.metadata.remove("origin");

        // Deduplicate layers
        layers = layers.into_iter().unique().collect();

        Ok(layers)
    }

    async fn assemble_layers_uncomposed(
        &mut self,
        assembly_mode: AssemblyMode,
        locked: LockedApp,
    ) -> Result<(Vec<ImageLayer>, Vec<LockedComponent>)> {
        let mut components = Vec::new();
        let mut layers = Vec::new();

        for mut c in locked.components {
            // Add the wasm module for the component as layers.
            let source = c
                .source
                .content
                .source
                .as_ref()
                .context("component loaded from disk should contain a file source")?;

            let source = parse_file_url(source.as_str())?;
            let layer = Self::wasm_layer(&source).await?;

            // Update the module source with the content ref of the layer.
            c.source.content = self.content_ref_for_layer(&layer);

            layers.push(layer);

            for dep in c.dependencies.values_mut() {
                self.assemble_dependency_layer(dep, &mut layers).await?;
            }

            for deps in c.trigger_dependencies.values_mut() {
                for dep in deps {
                    self.assemble_dependency_layer(dep, &mut layers).await?;
                }
            }

            c.files = self
                .assemble_content_layers(assembly_mode, &mut layers, c.files.as_slice())
                .await?;
            components.push(c);
        }

        Ok((layers, components))
    }

    /// Push the Wasm module for a component dependency as a layer, and update the
    /// dependency to refer to that layer rather than to its on-disk source.
    async fn assemble_dependency_layer(
        &self,
        dep: &mut LockedComponentDependency,
        layers: &mut Vec<ImageLayer>,
    ) -> Result<()> {
        let source = dep
            .source
            .content
            .source
            .as_ref()
            .context("dependency loaded from disk should contain a file source")?;
        let source = parse_file_url(source.as_str())?;

        let layer = Self::wasm_layer(&source).await?;

        dep.source.content = self.content_ref_for_layer(&layer);
        layers.push(layer);

        Ok(())
    }

    async fn assemble_layers_composed(
        &mut self,
        assembly_mode: AssemblyMode,
        locked: LockedApp,
    ) -> Result<(Vec<ImageLayer>, Vec<LockedComponent>)> {
        let mut components = Vec::new();
        let mut layers = Vec::new();

        let temp_dir =
            tempfile::tempdir().context("unable to create tempdir for precomposition")?;
        let working_dir = temp_dir.path();
        let locked_url = write_locked_app(&locked, working_dir)
            .await
            .context("unable to write locked app for precomposition")?;

        for mut c in locked.components {
            let trigger_deps = &c.trigger_dependencies;

            let composed = if trigger_deps.is_empty() {
                spin_compose::compose(&ComponentSourceLoaderFs, &c, async |a| Ok(a)).await?
            } else {
                // There are trigger deps (e.g. middleware): we need to hand off to the trigger
                // to do the composition.
                precompose_using_trigger(&c, &locked_url, working_dir).await?
            };

            let layer = ImageLayer::new(composed, WASM_LAYER_MEDIA_TYPE.to_string(), None);
            c.source.content = self.content_ref_for_layer(&layer);
            c.dependencies.clear();
            c.trigger_dependencies.clear();
            layers.push(layer);

            c.files = self
                .assemble_content_layers(assembly_mode, &mut layers, c.files.as_slice())
                .await?;
            components.push(c);
        }

        // Copied from `spin up`
        async fn write_locked_app(
            locked_app: &LockedApp,
            working_dir: &Path,
        ) -> Result<String, anyhow::Error> {
            let locked_path = working_dir.join("spin.lock");
            let locked_app_contents =
                serde_json::to_vec_pretty(&locked_app).context("failed to serialize locked app")?;
            tokio::fs::write(&locked_path, locked_app_contents)
                .await
                .with_context(|| format!("failed to write {}", quoted_path(&locked_path)))?;
            let locked_url = Url::from_file_path(&locked_path)
                .map_err(|_| {
                    anyhow::anyhow!("cannot convert to file URL: {}", quoted_path(&locked_path))
                })?
                .to_string();

            Ok(locked_url)
        }

        Ok((layers, components))
    }

    async fn assemble_content_layers(
        &mut self,
        assembly_mode: AssemblyMode,
        layers: &mut Vec<ImageLayer>,
        contents: &[ContentPath],
    ) -> Result<Vec<ContentPath>> {
        let mut files = Vec::new();
        for f in contents {
            let source = f
                .content
                .source
                .as_ref()
                .context("file mount loaded from disk should contain a file source")?;
            let source = parse_file_url(source.as_str())?;

            match assembly_mode {
                AssemblyMode::Archive => self
                    .push_archive_layer(&source, &mut files, layers)
                    .await
                    .context(format!(
                        "cannot push archive layer for source {}",
                        quoted_path(&source)
                    ))?,
                AssemblyMode::Simple => self
                    .push_file_layers(&source, &mut files, layers)
                    .await
                    .context(format!(
                        "cannot push file layers for source {}",
                        quoted_path(&source)
                    ))?,
            }
        }
        Ok(files)
    }

    /// Archive all of the files recursively under the source directory
    /// and push as a compressed archive layer
    async fn push_archive_layer(
        &mut self,
        source: &PathBuf,
        files: &mut Vec<ContentPath>,
        layers: &mut Vec<ImageLayer>,
    ) -> Result<()> {
        // Add all archived file entries to the locked app manifest
        for entry in WalkDir::new(source) {
            let entry = entry?;
            if !entry.file_type().is_file() {
                continue;
            }
            // Can unwrap because we got to 'entry' from walking 'source'
            let rel_path = entry.path().strip_prefix(source).unwrap();
            tracing::trace!("Adding asset {rel_path:?} to component files list");
            // Add content/path to the locked component files list
            let layer = Self::data_layer(entry.path(), DATA_MEDIATYPE.to_string()).await?;
            let content = self.content_ref_for_layer(&layer);
            files.push(ContentPath {
                content,
                path: rel_path.into(),
            });
        }

        // Only add the archive layer to the OCI manifest
        tracing::trace!("Adding archive layer for all files in source {:?}", &source);
        let working_dir = tempfile::tempdir()?;
        let archive_path = crate::utils::archive(source, &working_dir.keep())
            .await
            .context(format!(
                "Unable to create compressed archive for source {source:?}"
            ))?;
        let layer = Self::data_layer(archive_path.as_path(), ARCHIVE_MEDIATYPE.to_string()).await?;
        layers.push(layer);
        Ok(())
    }

    /// Recursively traverse the source directory and add layers for each file.
    async fn push_file_layers(
        &mut self,
        source: &PathBuf,
        files: &mut Vec<ContentPath>,
        layers: &mut Vec<ImageLayer>,
    ) -> Result<()> {
        // Traverse each mount directory, add all static assets as layers, then update the
        // locked application file with the file digest.
        tracing::trace!("Adding new layer per file under source {:?}", source);
        for entry in WalkDir::new(source) {
            let entry = entry?;
            if !entry.file_type().is_file() {
                continue;
            }
            // Can unwrap because we got to 'entry' from walking 'source'
            let rel_path = entry.path().strip_prefix(source).unwrap();
            // Paths must be in portable (forward slash) format in the registry,
            // so that they can be placed correctly on any host system
            let rel_path = portable_path(rel_path);

            tracing::trace!("Adding new layer for asset {rel_path:?}");
            // Construct and push layer, adding its digest to the locked component files Vec
            let layer = Self::data_layer(entry.path(), DATA_MEDIATYPE.to_string()).await?;
            let content = self.content_ref_for_layer(&layer);
            let content_inline = content.inline.is_some();
            files.push(ContentPath {
                content,
                path: rel_path,
            });
            // As a workaround for OCI implementations that don't support very small blobs,
            // don't push very small content that has been inlined into the manifest:
            // https://github.com/distribution/distribution/discussions/4029
            let skip_layer = content_inline;
            if !skip_layer {
                layers.push(layer);
            }
        }
        Ok(())
    }

    /// Pull a Spin application from an OCI registry.
    pub async fn pull(&mut self, reference: &str) -> Result<OciImageManifest> {
        let (manifest, _digest) = self.pull_with_digest(reference).await?;
        Ok(manifest)
    }

    /// Pull a Spin application from an OCI registry, returning the manifest
    /// and the manifest digest the reference resolved to.
    ///
    /// The manifest and locked application are cached under that digest (see
    /// [`Client::lockfile_path`]), so pulls of different artifacts from the
    /// same repository never overwrite each other's cached locked application.
    pub async fn pull_with_digest(
        &mut self,
        reference: &str,
    ) -> Result<(OciImageManifest, String)> {
        let reference: Reference = reference.parse().context("cannot parse reference")?;
        let auth = Self::auth(&reference).await?;

        // Pull the manifest from the registry.
        let (manifest, digest) = self.oci.pull_image_manifest(&reference, &auth).await?;

        let manifest_json = serde_json::to_string(&manifest)?;
        tracing::debug!("Pulled manifest: {}", manifest_json);

        // The manifest and locked app are cached under the resolved digest. A
        // reference without a digest is also cached under its tag (or `latest`)
        // for callers that look it up by that reference.
        let pinned = Reference::with_digest(
            reference.registry().to_owned(),
            reference.repository().to_owned(),
            digest.clone(),
        );
        let mut cache_refs = vec![pinned.whole()];
        if reference.digest().is_none() {
            cache_refs.push(reference.whole());
        }

        // Older published Spin apps feature the locked app config *as* the OCI manifest config layer,
        // while newer versions publish the locked app config as a generic layer alongside others.
        let locked_app_descriptor = locked_app_descriptor(&manifest)?;
        let mut locked_app_bytes = Vec::new();
        self.oci
            .pull_blob(&reference, locked_app_descriptor, &mut locked_app_bytes)
            .await?;
        let mut locked_app_prev_download_path = None;

        for cache_ref in &cache_refs {
            let m = self.manifest_path(cache_ref).await?;
            write_atomically(&m, manifest_json.as_bytes()).await?;
            match locked_app_prev_download_path.as_ref() {
                None => {
                    let locked_app_stm = self
                        .oci
                        .pull_blob_stream(&reference, locked_app_descriptor)
                        .await?;
                    locked_app_prev_download_path = Some(
                        self.write_locked_app_config(cache_ref, locked_app_stm)
                            .await?,
                    );
                }
                Some(path) => {
                    self.copy_existing_locked_app(path, cache_ref).await?;
                }
            }
        }

        // If a layer is a Wasm module, write it in the Wasm directory.
        // Otherwise, write it in the data directory (after unpacking if archive layer)
        stream::iter(&manifest.layers)
            .filter(|layer| future::ready(layer.media_type != SPIN_APPLICATION_MEDIA_TYPE))
            .map(|layer| {
                let this = &self;
                let reference = reference.clone();
                let digest = layer.digest.as_str().try_into();
                async move {
                    let digest = digest?; // inside the async because we need the map closure to be Future<Result> not Result<Future>

                    // Skip pulling if the digest already exists in the appropriate directory (and,
                    // for archives, is unpacked).
                    let is_cached = match layer.media_type.as_str() {
                        WASM_LAYER_MEDIA_TYPE | WASM_LAYER_MEDIA_TYPE_WKG => {
                            this.cache.wasm_file(&digest).is_ok()
                        }
                        ARCHIVE_MEDIATYPE => {
                            this.cache.data_file(&digest).is_ok()
                                && !this.cache.is_archive_pending(&digest)
                        }
                        _ => this.cache.data_file(&digest).is_ok(),
                    };

                    if is_cached {
                        tracing::debug!("Layer {} already exists in cache", &layer.digest);
                        return anyhow::Ok(());
                    }

                    tracing::debug!("Pulling layer {}", &layer.digest);
                    let stm = this.oci.pull_blob_stream(&reference, layer).await?;
                    match layer.media_type.as_str() {
                        WASM_LAYER_MEDIA_TYPE | WASM_LAYER_MEDIA_TYPE_WKG => {
                            this.cache.write_wasm_stream(stm, &digest).await?;
                        }
                        ARCHIVE_MEDIATYPE => {
                            unpack_archive_layer(&this.cache, stm, &digest).await?;
                        }
                        _ => {
                            this.cache.write_data_stream(stm, &digest).await?;
                        }
                    }
                    Ok(())
                }
            })
            .buffer_unordered(MAX_PARALLEL_PULL)
            .try_for_each(future::ok)
            .await?;
        tracing::info!("Pulled {}@{}", reference, digest);

        Ok((manifest, digest))
    }

    /// Get the cache directory for the manifest and locked app of a reference:
    /// `<cache_root>/registry/oci/manifests/<registry>/<repository>/<segment>`, where
    /// the segment is derived from the reference's digest if it has one, and
    /// otherwise is its tag (or `latest`).
    /// If the directory does not exist, this will create it.
    async fn reference_cache_dir(&self, reference: impl AsRef<str>) -> Result<PathBuf> {
        let reference: Reference = reference
            .as_ref()
            .parse()
            .context("cannot parse OCI reference")?;
        let segment = match reference.digest() {
            Some(digest) => digest_cache_segment(digest)?,
            None => reference.tag().unwrap_or(LATEST_TAG).to_owned(),
        };
        let p = self
            .cache
            .manifests_dir()
            .join(fs_safe_segment(reference.registry()))
            .join(reference.repository())
            .join(segment);

        if !p.is_dir() {
            fs::create_dir_all(&p).await.with_context(|| {
                format!(
                    "cannot create cache directory {} for OCI reference",
                    p.display()
                )
            })?;
        }

        Ok(p)
    }

    /// Get the file path to an OCI manifest given a reference.
    /// If the directory for the manifest does not exist, this will create it.
    async fn manifest_path(&self, reference: impl AsRef<str>) -> Result<PathBuf> {
        Ok(self
            .reference_cache_dir(reference)
            .await?
            .join(MANIFEST_FILE))
    }

    /// Get the file path to the cached locked app configuration given a reference.
    ///
    /// A reference that includes a digest maps to a location keyed by that
    /// digest. A reference without one maps to a location keyed by its tag (or
    /// `latest`), which a later pull of the same tag overwrites even if the tag
    /// then names a different artifact. To read the locked app of a specific
    /// pull, pass a reference pinned to the digest returned by
    /// [`Client::pull_with_digest`].
    pub async fn lockfile_path(&self, reference: impl AsRef<str>) -> Result<PathBuf> {
        Ok(self.reference_cache_dir(reference).await?.join(CONFIG_FILE))
    }

    /// Write the locked app config in the cache location of the given reference (see [`Client::lockfile_path`]).
    async fn write_locked_app_config(
        &self,
        reference: impl AsRef<str>,
        bytes: oci_client::client::SizedStream,
    ) -> Result<PathBuf> {
        tracing::debug!("Pulled config (streaming)");

        let c = self.lockfile_path(reference).await?;
        write_file_atomically_stream(&c, bytes).await?;
        Ok(c)
    }

    async fn copy_existing_locked_app(
        &self,
        existing_path: &Path,
        reference: impl AsRef<str>,
    ) -> Result<()> {
        let c = self.lockfile_path(reference).await?;
        tokio::fs::copy(existing_path, &c).await?;
        Ok(())
    }

    /// Create a new wasm layer based on a file.
    async fn wasm_layer(file: &Path) -> Result<ImageLayer> {
        tracing::trace!("Reading wasm module from {:?}", file);
        Ok(ImageLayer::new(
            fs::read(file)
                .await
                .with_context(|| format!("cannot read wasm module {}", quoted_path(file)))?,
            WASM_LAYER_MEDIA_TYPE.to_string(),
            None,
        ))
    }

    /// Create a new data layer based on a file.
    async fn data_layer(file: &Path, media_type: String) -> Result<ImageLayer> {
        tracing::trace!("Reading data file from {:?}", file);
        Ok(ImageLayer::new(
            fs::read(&file)
                .await
                .with_context(|| format!("cannot read file {}", quoted_path(file)))?,
            media_type,
            None,
        ))
    }

    fn content_ref_for_layer(&self, layer: &ImageLayer) -> ContentRef {
        ContentRef {
            // Inline small content as an optimization and to work around issues
            // with OCI implementations that don't support very small blobs.
            inline: (layer.data.len() <= self.opts.content_ref_inline_max_size)
                .then(|| layer.data.to_vec()),
            digest: Some(layer.sha256_digest()),
            ..Default::default()
        }
    }

    /// Save a credential set containing the registry username and password.
    pub async fn login(
        server: impl AsRef<str>,
        username: impl AsRef<str>,
        password: impl AsRef<str>,
    ) -> Result<()> {
        let registry = registry_from_input(server);

        // First, validate the credentials. If a user accidentally enters a wrong credential set, this
        // can catch the issue early rather than getting an error at the first operation that needs
        // to use the credentials (first time they do a push/pull/up).
        Self::validate_credentials(&registry, &username, &password).await?;

        // Save an encoded representation of the credential set in the local configuration file.
        let mut auth = AuthConfig::load_default().await?;
        auth.insert(registry, username, password)?;
        auth.save_default().await
    }

    /// Insert a token in the OCI client token cache.
    pub async fn insert_token(
        &mut self,
        reference: &Reference,
        op: RegistryOperation,
        token: RegistryTokenType,
    ) {
        self.oci.tokens.insert(reference, op, token).await;
    }

    /// Validate the credentials by attempting to send an authenticated request to the registry.
    async fn validate_credentials(
        server: impl AsRef<str>,
        username: impl AsRef<str>,
        password: impl AsRef<str>,
    ) -> Result<()> {
        let client = docker_registry::v2::Client::configure()
            .registry(server.as_ref())
            .insecure_registry(false)
            .username(Some(username.as_ref().into()))
            .password(Some(password.as_ref().into()))
            .build()
            .context("cannot create client to send authentication request to the registry")?;

        match client
            // We don't need to configure any scopes, we are only testing that the credentials are
            // valid for the intended registry.
            .authenticate(&[""])
            .await
        {
            Ok(_) => Ok(()),
            Err(e) => bail!(format!(
                "cannot authenticate as {} to registry {}: {}",
                username.as_ref(),
                server.as_ref(),
                e
            )),
        }
    }

    /// Construct the registry authentication based on the reference.
    async fn auth(reference: &Reference) -> Result<RegistryAuth> {
        let server = reference
            .resolve_registry()
            .strip_suffix('/')
            .unwrap_or_else(|| reference.resolve_registry());

        match AuthConfig::get_auth_from_default(server).await {
            Ok(c) => Ok(c),
            Err(_) => match docker_credential::get_credential(server) {
                Err(e) => {
                    tracing::trace!(
                        "Cannot retrieve credentials from Docker, attempting to use anonymous auth: {}",
                        e
                    );
                    Ok(RegistryAuth::Anonymous)
                }

                Ok(DockerCredential::UsernamePassword(username, password)) => {
                    tracing::trace!("Found Docker credentials");
                    Ok(RegistryAuth::Basic(username, password))
                }
                Ok(DockerCredential::IdentityToken(_)) => {
                    tracing::trace!(
                        "Cannot use contents of Docker config, identity token not supported. Using anonymous auth"
                    );
                    Ok(RegistryAuth::Anonymous)
                }
            },
        }
    }

    /// Build the OCI client configuration given the insecure option.
    fn build_config(insecure: bool) -> oci_client::client::ClientConfig {
        let protocol = if insecure {
            oci_client::client::ClientProtocol::Http
        } else {
            oci_client::client::ClientProtocol::Https
        };

        oci_client::client::ClientConfig {
            protocol,
            default_token_expiration_secs: DEFAULT_TOKEN_EXPIRATION_SECS,
            ..Default::default()
        }
    }
}

/// Unpack contents of the provided archive layer, represented by bytes and its
/// corresponding digest, into the provided cache.
/// A temporary staging directory is created via tempfile::tempdir() to store
/// the unpacked contents prior to writing to the cache.
pub async fn unpack_archive_layer(
    cache: &Cache,
    bytes: impl Stream<Item = Result<bytes::Bytes, std::io::Error>> + Unpin,
    digest: &spin_common::sha256::ContentDigest,
) -> Result<()> {
    // Mark the archive as not yet unpacked (do this before caching the archive so
    // that if this fails we don't get an unmarked archive in the cache).
    cache.mark_archive_pending(digest).await?;
    // Write archive layer to cache as usual
    cache.write_data_stream(bytes, digest).await?;

    // Unpack archive into a staging dir
    let path = cache
        .data_file(digest)
        .context("unable to read archive layer from cache")?;
    let staging_dir = tempfile::tempdir()?;
    crate::utils::unarchive(path.as_ref(), staging_dir.path()).await?;

    // Traverse unpacked contents and if a file, write to cache by digest
    // (if it doesn't already exist)
    for entry in WalkDir::new(staging_dir.path()) {
        let entry = entry?;
        if entry.file_type().is_file() && !entry.file_type().is_dir() {
            let bytes = tokio::fs::read(entry.path()).await?;
            let digest = ContentDigest::from_content(&bytes);
            if cache.data_file(&digest).is_ok() {
                tracing::debug!(
                    "Skipping unpacked asset {:?}; file already exists",
                    entry.path()
                );
            } else {
                tracing::debug!("Adding unpacked asset {:?} to cache", entry.path());
                cache.write_data(bytes, &digest).await?;
            }
        }
    }

    // Unpacking is complete so we can remove the pending marker.
    // An error here should *not* block the pull - it just means we will
    // redundantly re-pull and re-unpack next time.
    if let Err(e) = cache.unmark_archive_pending(digest).await {
        tracing::warn!(
            "Failed to delete archive pending marker for {}: {e}",
            digest.as_ref()
        );
    }

    Ok(())
}

fn digest_from_url(manifest_url: &str) -> Option<String> {
    // The URL is in the form "https://host/v2/refname/manifests/sha256:..."
    let manifest_url = Url::parse(manifest_url).ok()?;
    let mut segments = manifest_url.path_segments()?;
    let last = segments.next_back()?;
    if last.contains(':') {
        Some(last.to_owned())
    } else {
        None
    }
}

fn registry_from_input(server: impl AsRef<str>) -> String {
    // We want to allow a user to login to both https://ghcr.io and ghcr.io.
    let server = server.as_ref();
    let server = match server.parse::<Url>() {
        Ok(url) => match url.host_str() {
            Some(host) => match url.port() {
                Some(port) => format!("{host}:{port}"),
                None => host.to_string(),
            },
            None => server.to_string(),
        },
        Err(_) => server.to_string(),
    };
    // DockerHub is commonly referenced as 'docker.io' but needs to be 'index.docker.io'
    match server.as_str() {
        "docker.io" => "index.docker.io".to_string(),
        _ => server,
    }
}

fn all_annotations(
    locked_app: &LockedApp,
    explicit: Option<BTreeMap<String, String>>,
    predefined: InferPredefinedAnnotations,
) -> Option<BTreeMap<String, String>> {
    use spin_locked_app::{APP_DESCRIPTION_KEY, APP_NAME_KEY, APP_VERSION_KEY, MetadataKey};
    const APP_AUTHORS_KEY: MetadataKey<Vec<String>> = MetadataKey::new("authors");

    if predefined == InferPredefinedAnnotations::None {
        return explicit;
    }

    // We will always, at minimum, have a `created` annotation, so if we don't already have an
    // anootations collection then we may as well create one now...
    let mut current = explicit.unwrap_or_default();

    let authors = locked_app
        .get_metadata(APP_AUTHORS_KEY)
        .unwrap_or_default()
        .unwrap_or_default();
    if !authors.is_empty() {
        let authors = authors.join(", ");
        add_inferred(
            &mut current,
            oci_client::annotations::ORG_OPENCONTAINERS_IMAGE_AUTHORS,
            Some(authors),
        );
    }

    let name = locked_app.get_metadata(APP_NAME_KEY).unwrap_or_default();
    add_inferred(
        &mut current,
        oci_client::annotations::ORG_OPENCONTAINERS_IMAGE_TITLE,
        name,
    );

    let description = locked_app
        .get_metadata(APP_DESCRIPTION_KEY)
        .unwrap_or_default();
    add_inferred(
        &mut current,
        oci_client::annotations::ORG_OPENCONTAINERS_IMAGE_DESCRIPTION,
        description,
    );

    let version = locked_app.get_metadata(APP_VERSION_KEY).unwrap_or_default();
    add_inferred(
        &mut current,
        oci_client::annotations::ORG_OPENCONTAINERS_IMAGE_VERSION,
        version,
    );

    let created = chrono::Utc::now().to_rfc3339();
    add_inferred(
        &mut current,
        oci_client::annotations::ORG_OPENCONTAINERS_IMAGE_CREATED,
        Some(created),
    );

    Some(current)
}

fn add_inferred(map: &mut BTreeMap<String, String>, key: &str, value: Option<String>) {
    if let Some(value) = value
        && let std::collections::btree_map::Entry::Vacant(e) = map.entry(key.to_string())
    {
        e.insert(value);
    }
}

const SPIN_LOCKED_URL: &str = "SPIN_LOCKED_URL";
const SPIN_WORKING_DIR: &str = "SPIN_WORKING_DIR";

async fn precompose_using_trigger(
    c: &LockedComponent,
    locked_url: &str,
    working_dir: &Path,
) -> Result<Vec<u8>, spin_compose::ComposeError> {
    use spin_compose::ComposeError;

    let Some(resolve_extras_using) = c
        .metadata
        .get("resolve-trigger-dependencies-using")
        .and_then(|v| v.as_str())
    else {
        return spin_compose::compose(&ComponentSourceLoaderFs, c, async |a| Ok(a)).await;
    };

    let resolver_subcmd = match resolve_extras_using {
        "http" | "redis" => vec!["trigger".into(), resolve_extras_using.into()],
        _ => vec![format!("trigger-{resolve_extras_using}")],
    };

    let mut cmd = tokio::process::Command::new(std::env::current_exe().unwrap());
    cmd.args(resolver_subcmd)
        .args(["--precompose-only", "--precompose-component-id"])
        .arg(&c.id)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .env("SPIN_PLUGINS_SUPPRESS_COMPATIBILITY_WARNINGS", "1")
        .env(SPIN_LOCKED_URL, locked_url)
        .env(SPIN_WORKING_DIR, working_dir);

    let child = cmd
        .spawn()
        .map_err(|e| ComposeError::PrepareError(e.into()))?;

    let trigger_out = child
        .wait_with_output()
        .await
        .map_err(|e| ComposeError::PrepareError(e.into()))?;

    if !trigger_out.status.success() {
        return Err(ComposeError::PrepareError(anyhow::anyhow!(
            "unable to compose additional components for {} using `{}`",
            c.id,
            resolve_extras_using
        )));
    }

    let composed = trigger_out.stdout;
    Ok(composed)
}

/// Takes a relative path and turns it into a format that is safe
/// for putting into a registry where it might end up on any host.
#[cfg(target_os = "windows")]
fn portable_path(rel_path: &Path) -> PathBuf {
    assert!(
        rel_path.is_relative(),
        "portable_path requires paths to be relative"
    );
    let portable_path = rel_path.to_string_lossy().replace('\\', "/");
    PathBuf::from(portable_path)
}

/// Takes a relative path and turns it into a format that is safe
/// for putting into a registry where it might end up on any host.
/// This is a no-op on Unix systems, but is needed for Windows.
#[cfg(not(target_os = "windows"))]
fn portable_path(rel_path: &Path) -> PathBuf {
    rel_path.into()
}

/// Returns the descriptor of the blob holding the locked app config: the
/// locked app layer if the manifest has one, otherwise the manifest config
/// (older published Spin apps, and Wasm packages).
pub(crate) fn locked_app_descriptor(
    manifest: &OciImageManifest,
) -> Result<&oci_client::manifest::OciDescriptor> {
    let mut app_layers = manifest
        .layers
        .iter()
        .filter(|layer| layer.media_type == SPIN_APPLICATION_MEDIA_TYPE);
    match (app_layers.next(), app_layers.next()) {
        (None, _) => Ok(&manifest.config),
        (Some(layer), None) => Ok(layer),
        (Some(_), Some(_)) => bail!("OCI manifest contains more than one locked app layer"),
    }
}

/// Checks that `content` matches `digest` (`<algorithm>:<hex>`).
pub(crate) fn verify_digest(
    content: &[u8],
    digest: &spin_common::sha256::ContentDigest,
) -> Result<()> {
    use sha2::Digest;

    let Some((algorithm, expected)) = digest.as_ref().split_once(':') else {
        bail!("invalid digest {digest:?}");
    };
    let actual = match algorithm {
        "sha256" => format!("{:x}", sha2::Sha256::digest(content)),
        "sha384" => format!("{:x}", sha2::Sha384::digest(content)),
        "sha512" => format!("{:x}", sha2::Sha512::digest(content)),
        _ => bail!("unsupported digest algorithm in {digest:?}"),
    };
    if actual != expected {
        bail!("content does not match digest {digest} (found {algorithm}:{actual})");
    }
    Ok(())
}

/// Returns the cache path segment for a manifest digest. The segment starts
/// with `@`, which a tag cannot contain, so a digest location never coincides
/// with the location of a tag in the same repository.
fn digest_cache_segment(digest: &str) -> Result<String> {
    let valid = digest.split_once(':').is_some_and(|(algorithm, encoded)| {
        !algorithm.is_empty()
            && !encoded.is_empty()
            && algorithm
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"+._-".contains(&b))
            && encoded
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"=_-".contains(&b))
    });
    if !valid {
        bail!("invalid manifest digest {digest:?}");
    }
    Ok(format!("@{}", digest.replace(':', "_")))
}

/// Writes `bytes` to `path` through a temporary file in the same directory
/// that is then renamed over `path`, so a concurrent reader sees either the
/// previous content or the new content, never a partial file.
async fn write_atomically(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = temp_file_beside(path)?;
    fs::write(tmp.path(), bytes).await?;
    tmp.persist(path)
        .with_context(|| format!("cannot write {}", quoted_path(path)))?;
    Ok(())
}

/// Takes a string intended for use as part of a path and makes it
/// compatible with the local filesystem.
#[cfg(target_os = "windows")]
fn fs_safe_segment(segment: &str) -> impl AsRef<Path> {
    segment.replace(':', "_")
}

/// Takes a string intended for use as part of a path and makes it
/// compatible with the local filesystem.
/// This is a no-op on Unix systems, but is needed for Windows.
#[cfg(not(target_os = "windows"))]
fn fs_safe_segment(segment: &str) -> impl AsRef<Path> + '_ {
    segment
}

#[cfg(test)]
mod test {
    use super::*;
    use wit_parser::{LiftLowerAbi, ManglingAndAbi};

    #[test]
    fn can_parse_digest_from_manifest_url() {
        let manifest_url = "https://ghcr.io/v2/itowlson/osf/manifests/sha256:0a867093096e0ef01ef749b12b6e7a90e4952eda107f89a676eeedce63a8361f";
        let digest = digest_from_url(manifest_url).unwrap();
        assert_eq!(
            "sha256:0a867093096e0ef01ef749b12b6e7a90e4952eda107f89a676eeedce63a8361f",
            digest
        );
    }

    #[test]
    fn can_derive_registry_from_input() {
        #[derive(Clone)]
        struct TestCase {
            input: &'static str,
            want: &'static str,
        }
        let tests: Vec<TestCase> = [
            TestCase {
                input: "docker.io",
                want: "index.docker.io",
            },
            TestCase {
                input: "index.docker.io",
                want: "index.docker.io",
            },
            TestCase {
                input: "https://ghcr.io",
                want: "ghcr.io",
            },
            TestCase {
                input: "example.com:5000",
                want: "example.com:5000",
            },
            TestCase {
                input: "https://example.com:5000",
                want: "example.com:5000",
            },
        ]
        .to_vec();

        for tc in tests {
            assert_eq!(tc.want, registry_from_input(tc.input));
        }
    }

    // Convenience wrapper for deserializing from literal JSON
    #[macro_export]
    #[allow(missing_docs)] // it's test-only, but rust-analyzer gets mad
    macro_rules! from_json {
        ($($json:tt)+) => {
            serde_json::from_value(serde_json::json!($($json)+)).expect("valid json")
        };
    }

    fn file_url(path: impl AsRef<Path>) -> String {
        Url::from_file_path(path)
            .expect("should convert test path to file URL")
            .to_string()
    }

    #[tokio::test]
    async fn can_assemble_layers() {
        use spin_locked_app::locked::LockedComponent;
        use tokio::io::AsyncWriteExt;

        let working_dir = tempfile::tempdir().unwrap();

        // Set up component/file directory tree
        //
        // create component1 and component2 dirs
        let _ = tokio::fs::create_dir(working_dir.path().join("component1").as_path()).await;
        let _ = tokio::fs::create_dir(working_dir.path().join("component2").as_path()).await;

        // create component "wasm" files
        let mut c1 = tokio::fs::File::create(working_dir.path().join("component1.wasm"))
            .await
            .expect("should create component wasm file");
        c1.write_all(b"c1")
            .await
            .expect("should write component wasm contents");
        let mut c2 = tokio::fs::File::create(working_dir.path().join("component2.wasm"))
            .await
            .expect("should create component wasm file");
        c2.write_all(b"c2")
            .await
            .expect("should write component wasm contents");

        // component1 files
        let mut c1f1 = tokio::fs::File::create(working_dir.path().join("component1").join("bar"))
            .await
            .expect("should create component file");
        c1f1.write_all(b"bar")
            .await
            .expect("should write file contents");
        let mut c1f2 = tokio::fs::File::create(working_dir.path().join("component1").join("baz"))
            .await
            .expect("should create component file");
        c1f2.write_all(b"baz")
            .await
            .expect("should write file contents");

        // component2 files
        let mut c2f1 = tokio::fs::File::create(working_dir.path().join("component2").join("baz"))
            .await
            .expect("should create component file");
        c2f1.write_all(b"baz")
            .await
            .expect("should write file contents");

        // create a component with dependencies
        const TEST_WIT: &str = "
        package test:test;

        interface a {
            a: func();
        }

        world dep-a {
            export a;
        }

        world root {
            import a;
        }
        ";

        let root = generate_dummy_component(TEST_WIT, "root");
        let dep_a = generate_dummy_component(TEST_WIT, "dep-a");

        let mut r = tokio::fs::File::create(working_dir.path().join("root.wasm"))
            .await
            .expect("should create component wasm file");
        r.write_all(&root)
            .await
            .expect("should write component wasm contents");

        let mut a = tokio::fs::File::create(working_dir.path().join("dep_a.wasm"))
            .await
            .expect("should create component wasm file");
        a.write_all(&dep_a)
            .await
            .expect("should write component wasm contents");

        #[derive(Clone)]
        struct TestCase {
            name: &'static str,
            opts: Option<ClientOpts>,
            locked_components: Vec<LockedComponent>,
            expected_layer_count: usize,
            expected_error: Option<&'static str>,
            compose_mode: ComposeMode,
        }

        let tests: Vec<TestCase> = [
            TestCase {
                name: "Two component layers",
                opts: None,
                locked_components: from_json!([{
                    "id": "component1",
                    "source": {
                        "content_type": "application/wasm",
                        "source": file_url(working_dir.path().join("component1.wasm")),
                        "digest": "digest",
                }},
                {
                    "id": "component2",
                    "source": {
                        "content_type": "application/wasm",
                        "source": file_url(working_dir.path().join("component2.wasm")),
                        "digest": "digest",
                }}]),
                expected_layer_count: 2,
                expected_error: None,
                compose_mode: ComposeMode::Skip,
            },
            TestCase {
                name: "One component layer and two file layers",
                opts: Some(ClientOpts {
                    content_ref_inline_max_size: 0,
                }),
                locked_components: from_json!([{
                "id": "component1",
                "source": {
                    "content_type": "application/wasm",
                    "source": file_url(working_dir.path().join("component1.wasm")),
                    "digest": "digest",
                },
                "files": [
                    {
                        "source": file_url(working_dir.path().join("component1")),
                        "path": working_dir.path().join("component1").join("bar").to_str().unwrap()
                    },
                    {
                        "source": file_url(working_dir.path().join("component1")),
                        "path": working_dir.path().join("component1").join("baz").to_str().unwrap()
                    }
                ]
                }]),
                expected_layer_count: 3,
                expected_error: None,
                compose_mode: ComposeMode::Skip,
            },
            TestCase {
                name: "One component layer and one file with inlined content",
                opts: None,
                locked_components: from_json!([{
                "id": "component1",
                "source": {
                    "content_type": "application/wasm",
                    "source": file_url(working_dir.path().join("component1.wasm")),
                    "digest": "digest",
                },
                "files": [
                    {
                        "source": file_url(working_dir.path().join("component1")),
                        "path": working_dir.path().join("component1").join("bar").to_str().unwrap()
                    }
                ]
                }]),
                expected_layer_count: 1,
                expected_error: None,
                compose_mode: ComposeMode::Skip,
            },
            TestCase {
                name: "One component layer and one dependency component layer skipping composition",
                opts: Some(ClientOpts {
                    content_ref_inline_max_size: 0,
                }),
                locked_components: from_json!([{
                "id": "component1",
                "source": {
                    "content_type": "application/wasm",
                    "source": file_url(working_dir.path().join("component1.wasm")),
                    "digest": "digest",
                },
                "dependencies": {
                    "test:comp2": {
                        "source": {
                            "content_type": "application/wasm",
                            "source": file_url(working_dir.path().join("component2.wasm")),
                            "digest": "digest",
                        },
                        "export": null,
                    }
                }
                }]),
                expected_layer_count: 2,
                expected_error: None,
                compose_mode: ComposeMode::Skip,
            },
            TestCase {
                name: "One component layer and one trigger dependency layer skipping composition",
                opts: Some(ClientOpts {
                    content_ref_inline_max_size: 0,
                }),
                locked_components: from_json!([{
                "id": "component1",
                "source": {
                    "content_type": "application/wasm",
                    "source": file_url(working_dir.path().join("component1.wasm")),
                    "digest": "digest",
                },
                "trigger_dependencies": {
                    "middleware": [{
                        "source": {
                            "content_type": "application/wasm",
                            "source": file_url(working_dir.path().join("component2.wasm")),
                            "digest": "digest",
                        },
                        "export": null,
                    }]
                }
                }]),
                expected_layer_count: 2,
                expected_error: None,
                compose_mode: ComposeMode::Skip,
            },
            TestCase {
                name: "Component has no source",
                opts: None,
                locked_components: from_json!([{
                "id": "component1",
                "source": {
                    "content_type": "application/wasm",
                    "source": "",
                    "digest": "digest",
                }
                }]),
                expected_layer_count: 0,
                expected_error: Some("Invalid URL: \"\""),
                compose_mode: ComposeMode::Skip,
            },
            TestCase {
                name: "Duplicate component sources",
                opts: None,
                locked_components: from_json!([{
                    "id": "component1",
                    "source": {
                        "content_type": "application/wasm",
                        "source": file_url(working_dir.path().join("component1.wasm")),
                        "digest": "digest",
                }},
                {
                    "id": "component2",
                    "source": {
                        "content_type": "application/wasm",
                        "source": file_url(working_dir.path().join("component1.wasm")),
                        "digest": "digest",
                }}]),
                expected_layer_count: 1,
                expected_error: None,
                compose_mode: ComposeMode::Skip,
            },
            TestCase {
                name: "Duplicate file paths",
                opts: Some(ClientOpts {
                    content_ref_inline_max_size: 0,
                }),
                locked_components: from_json!([{
                "id": "component1",
                "source": {
                    "content_type": "application/wasm",
                    "source": file_url(working_dir.path().join("component1.wasm")),
                    "digest": "digest",
                },
                "files": [
                    {
                        "source": file_url(working_dir.path().join("component1")),
                        "path": working_dir.path().join("component1").join("bar").to_str().unwrap()
                    },
                    {
                        "source": file_url(working_dir.path().join("component1")),
                        "path": working_dir.path().join("component1").join("baz").to_str().unwrap()
                    }
                ]},
                {
                    "id": "component2",
                    "source": {
                        "content_type": "application/wasm",
                        "source": file_url(working_dir.path().join("component2.wasm")),
                        "digest": "digest",
                },
                "files": [
                    {
                        "source": file_url(working_dir.path().join("component2")),
                        "path": working_dir.path().join("component2").join("baz").to_str().unwrap()
                    }
                ]
                }]),
                expected_layer_count: 4,
                expected_error: None,
                compose_mode: ComposeMode::Skip,
            },
            TestCase {
                name: "One component layer and one dependency component layer with composition",
                opts: Some(ClientOpts {
                    content_ref_inline_max_size: 0,
                }),
                locked_components: from_json!([{
                "id": "component-with-deps",
                "source": {
                    "content_type": "application/wasm",
                    "source": file_url(working_dir.path().join("root.wasm")),
                    "digest": "digest",
                },
                "dependencies": {
                    "test:test/a": {
                        "source": {
                            "content_type": "application/wasm",
                            "source": file_url(working_dir.path().join("dep_a.wasm")),
                            "digest": "digest",
                        },
                        "export": null,
                    }
                }
                }]),
                expected_layer_count: 1,
                expected_error: None,
                compose_mode: ComposeMode::All,
            },
        ]
        .to_vec();

        for tc in tests {
            let triggers = Default::default();
            let metadata = Default::default();
            let variables = Default::default();
            let mut locked = LockedApp {
                spin_lock_version: Default::default(),
                components: tc.locked_components,
                triggers,
                metadata,
                variables,
                must_understand: Default::default(),
                host_requirements: Default::default(),
            };

            let mut client = Client::new(false, Some(working_dir.path().to_path_buf()))
                .await
                .expect("should create new client");
            if let Some(o) = tc.opts {
                client.opts = o;
            }

            match tc.expected_error {
                Some(e) => {
                    assert_eq!(
                        e,
                        client
                            .assemble_layers(&mut locked, AssemblyMode::Simple, tc.compose_mode)
                            .await
                            .unwrap_err()
                            .to_string(),
                        "{}",
                        tc.name
                    )
                }
                None => {
                    assert_eq!(
                        tc.expected_layer_count,
                        client
                            .assemble_layers(&mut locked, AssemblyMode::Simple, tc.compose_mode)
                            .await
                            .unwrap()
                            .len(),
                        "{}",
                        tc.name
                    )
                }
            }
        }
    }

    /// Regression test: when composition is skipped, a component's trigger dependencies
    /// (e.g. HTTP middleware) must be pushed as layers in their own right. Previously
    /// they were published still pointing at the pushing machine's filesystem, which made
    /// the resulting image unusable anywhere else.
    #[tokio::test]
    async fn skipping_composition_pushes_trigger_dependency_layers() {
        use tokio::io::AsyncWriteExt;

        let working_dir = tempfile::tempdir().unwrap();

        for name in ["component1.wasm", "middleware.wasm"] {
            let mut f = tokio::fs::File::create(working_dir.path().join(name))
                .await
                .expect("should create wasm file");
            f.write_all(name.as_bytes())
                .await
                .expect("should write wasm contents");
        }

        let mut locked = LockedApp {
            spin_lock_version: Default::default(),
            components: from_json!([{
                "id": "component1",
                "source": {
                    "content_type": "application/wasm",
                    "source": file_url(working_dir.path().join("component1.wasm")),
                    "digest": "digest",
                },
                "trigger_dependencies": {
                    "middleware": [{
                        "source": {
                            "content_type": "application/wasm",
                            "source": file_url(working_dir.path().join("middleware.wasm")),
                            "digest": "digest",
                        },
                        "export": null,
                    }]
                }
            }]),
            triggers: Default::default(),
            metadata: Default::default(),
            variables: Default::default(),
            must_understand: Default::default(),
            host_requirements: Default::default(),
        };

        let mut client = Client::new(false, Some(working_dir.path().to_path_buf()))
            .await
            .expect("should create new client");
        client.opts = ClientOpts {
            content_ref_inline_max_size: 0,
        };

        let layers = client
            .assemble_layers(&mut locked, AssemblyMode::Simple, ComposeMode::Skip)
            .await
            .expect("should assemble layers");

        assert_eq!(
            2,
            layers.len(),
            "expected one layer for the component and one for its trigger dependency"
        );

        let dep = &locked.components[0].trigger_dependencies["middleware"][0];
        assert!(
            dep.source.content.source.is_none(),
            "trigger dependency should no longer refer to a local file, but got {:?}",
            dep.source.content.source
        );
        assert!(
            dep.source.content.digest.is_some(),
            "trigger dependency should refer to its pushed layer by digest"
        );
    }

    fn generate_dummy_component(wit: &str, world: &str) -> Vec<u8> {
        let mut resolve = wit_parser::Resolve::default();
        let package_id = resolve.push_str("test", wit).expect("should parse WIT");
        let world_id = resolve
            .select_world(&[package_id], Some(world))
            .expect("should select world");

        let mut wasm = wit_component::dummy_module(
            &resolve,
            world_id,
            ManglingAndAbi::Legacy(LiftLowerAbi::Sync),
        );
        wit_component::embed_component_metadata(
            &mut wasm,
            &resolve,
            world_id,
            wit_component::StringEncoding::UTF8,
            false,
        )
        .expect("should embed component metadata");

        wit_component::ComponentEncoder::default()
            .validate(true)
            .module(&wasm)
            .expect("should set module")
            .encode()
            .expect("should encode component")
    }

    fn annotatable_app() -> LockedApp {
        let mut meta_builder = spin_locked_app::values::ValuesMapBuilder::new();
        meta_builder
            .string("name", "this-is-spinal-tap")
            .string("version", "11.11.11")
            .string("description", "")
            .string_array("authors", vec!["Marty DiBergi", "Artie Fufkin"]);
        let metadata = meta_builder.build();
        LockedApp {
            spin_lock_version: Default::default(),
            must_understand: vec![],
            metadata,
            host_requirements: Default::default(),
            variables: Default::default(),
            triggers: Default::default(),
            components: Default::default(),
        }
    }

    fn as_annotations(annotations: &[(&str, &str)]) -> Option<BTreeMap<String, String>> {
        Some(
            annotations
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        )
    }

    #[test]
    fn no_annotations_no_infer_result_is_no_annotations() {
        let locked_app = annotatable_app();
        let explicit = None;
        let infer = InferPredefinedAnnotations::None;

        assert!(all_annotations(&locked_app, explicit, infer).is_none());
    }

    #[test]
    fn explicit_annotations_no_infer_result_is_explicit_annotations() {
        let locked_app = annotatable_app();
        let explicit = as_annotations(&[("volume", "11"), ("dimensions", "feet")]);
        let infer = InferPredefinedAnnotations::None;

        let annotations =
            all_annotations(&locked_app, explicit, infer).expect("should still have annotations");
        assert_eq!(2, annotations.len());
        assert_eq!("11", annotations.get("volume").unwrap());
        assert_eq!("feet", annotations.get("dimensions").unwrap());
    }

    #[test]
    fn no_annotations_infer_all_result_is_auto_annotations() {
        let locked_app = annotatable_app();
        let explicit = None;
        let infer = InferPredefinedAnnotations::All;

        let annotations =
            all_annotations(&locked_app, explicit, infer).expect("should now have annotations");
        assert_eq!(4, annotations.len());
        assert_eq!(
            "Marty DiBergi, Artie Fufkin",
            annotations
                .get(oci_client::annotations::ORG_OPENCONTAINERS_IMAGE_AUTHORS)
                .expect("should have authors annotation")
        );
        assert_eq!(
            "this-is-spinal-tap",
            annotations
                .get(oci_client::annotations::ORG_OPENCONTAINERS_IMAGE_TITLE)
                .expect("should have title annotation")
        );
        assert_eq!(
            "11.11.11",
            annotations
                .get(oci_client::annotations::ORG_OPENCONTAINERS_IMAGE_VERSION)
                .expect("should have version annotation")
        );
        assert!(
            !annotations
                .contains_key(oci_client::annotations::ORG_OPENCONTAINERS_IMAGE_DESCRIPTION),
            "empty description should not have generated annotation"
        );
        assert!(
            annotations.contains_key(oci_client::annotations::ORG_OPENCONTAINERS_IMAGE_CREATED),
            "creation annotation should have been generated"
        );
    }

    #[test]
    fn explicit_annotations_infer_all_gets_both_sets() {
        let locked_app = annotatable_app();
        let explicit = as_annotations(&[("volume", "11"), ("dimensions", "feet")]);
        let infer = InferPredefinedAnnotations::All;

        let annotations =
            all_annotations(&locked_app, explicit, infer).expect("should still have annotations");
        assert_eq!(6, annotations.len());
        assert_eq!(
            "11",
            annotations
                .get("volume")
                .expect("should have retained explicit annotation")
        );
        assert_eq!(
            "Marty DiBergi, Artie Fufkin",
            annotations
                .get(oci_client::annotations::ORG_OPENCONTAINERS_IMAGE_AUTHORS)
                .expect("should have authors annotation")
        );
    }

    #[test]
    fn explicit_annotations_take_precedence_over_inferred() {
        let locked_app = annotatable_app();
        let explicit = as_annotations(&[
            ("volume", "11"),
            (
                oci_client::annotations::ORG_OPENCONTAINERS_IMAGE_AUTHORS,
                "David St Hubbins, Nigel Tufnel",
            ),
        ]);
        let infer = InferPredefinedAnnotations::All;

        let annotations =
            all_annotations(&locked_app, explicit, infer).expect("should still have annotations");
        assert_eq!(
            5,
            annotations.len(),
            "should have one custom, one predefined explicit, and three inferred"
        );
        assert_eq!(
            "11",
            annotations
                .get("volume")
                .expect("should have retained explicit annotation")
        );
        assert_eq!(
            "David St Hubbins, Nigel Tufnel",
            annotations
                .get(oci_client::annotations::ORG_OPENCONTAINERS_IMAGE_AUTHORS)
                .expect("should have authors annotation"),
            "explicit authors should have taken precedence"
        );
    }

    const DIGEST_A: &str =
        "sha256:0a867093096e0ef01ef749b12b6e7a90e4952eda107f89a676eeedce63a8361f";
    const DIGEST_B: &str =
        "sha256:1b867093096e0ef01ef749b12b6e7a90e4952eda107f89a676eeedce63a8361f";

    fn descriptor(media_type: &str, digest: &str) -> oci_client::manifest::OciDescriptor {
        oci_client::manifest::OciDescriptor {
            media_type: media_type.to_owned(),
            digest: digest.to_owned(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn lockfile_path_is_keyed_by_digest() -> anyhow::Result<()> {
        let cache_dir = tempfile::tempdir()?;
        let client = Client::new(false, Some(cache_dir.path().to_owned())).await?;
        let repo = "example.com/org/app";

        let a = client.lockfile_path(format!("{repo}@{DIGEST_A}")).await?;
        let b = client.lockfile_path(format!("{repo}@{DIGEST_B}")).await?;
        let latest = client.lockfile_path(repo).await?;
        let tagged = client.lockfile_path(format!("{repo}:v1")).await?;
        let tagged_and_pinned = client
            .lockfile_path(format!("{repo}:v1@{DIGEST_A}"))
            .await?;

        // Different artifacts from one repository never share a location, and a
        // digest location is distinct from the tag and `latest` locations.
        assert_ne!(a, b);
        assert_ne!(a, latest);
        assert_ne!(a, tagged);
        assert_ne!(b, latest);
        // A reference with both a tag and a digest is located by its digest.
        assert_eq!(a, tagged_and_pinned);
        assert!(a.ends_with(format!("@{}/{CONFIG_FILE}", DIGEST_A.replace(':', "_"))));
        Ok(())
    }

    #[test]
    fn digest_cache_segment_rejects_unsafe_digests() {
        assert_eq!(
            digest_cache_segment(DIGEST_A).unwrap(),
            format!("@{}", DIGEST_A.replace(':', "_"))
        );
        for digest in [
            "",
            "sha256",
            "sha256:",
            ":abc",
            "sha256:../../etc",
            "sha256:abc/def",
            "sha256:abc\\def",
            "../sha256:abc",
            "SHA256:abc",
        ] {
            assert!(
                digest_cache_segment(digest).is_err(),
                "digest {digest:?} should be rejected"
            );
        }
    }

    #[test]
    fn locked_app_descriptor_prefers_locked_app_layer() {
        let mut manifest = OciImageManifest {
            config: descriptor("application/vnd.oci.image.config.v1+json", DIGEST_A),
            layers: vec![descriptor(WASM_LAYER_MEDIA_TYPE, DIGEST_A)],
            ..Default::default()
        };
        // Older apps and Wasm packages: the config blob holds the locked app.
        assert_eq!(locked_app_descriptor(&manifest).unwrap().digest, DIGEST_A);

        manifest
            .layers
            .push(descriptor(SPIN_APPLICATION_MEDIA_TYPE, DIGEST_B));
        assert_eq!(locked_app_descriptor(&manifest).unwrap().digest, DIGEST_B);

        manifest
            .layers
            .push(descriptor(SPIN_APPLICATION_MEDIA_TYPE, DIGEST_A));
        locked_app_descriptor(&manifest).expect_err("two locked app layers are ambiguous");
    }

    #[test]
    fn verify_digest_checks_content() {
        let content = b"locked app";
        let sha256 = ContentDigest::from_content(content);
        verify_digest(content, &sha256).unwrap();
        verify_digest(b"other app", &sha256).expect_err("content differs");
        verify_digest(content, &DIGEST_A.try_into().unwrap()).expect_err("content differs");
        verify_digest(
            content,
            &"md5:0123456701234567012345670123456701234567012345670123456701234567"
                .try_into()
                .unwrap(),
        )
        .expect_err("unsupported algorithm");
    }

    #[tokio::test]
    async fn write_atomically_replaces_content() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(CONFIG_FILE);
        write_atomically(&path, b"first").await?;
        write_atomically(&path, b"second").await?;
        assert_eq!(std::fs::read(&path)?, b"second");
        // No temporary file is left behind.
        assert_eq!(std::fs::read_dir(dir.path())?.count(), 1);
        // The file gets the mode `fs::write` would give it, not 0600.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let reference = dir.path().join("reference");
            std::fs::write(&reference, b"")?;
            let expected = std::fs::metadata(&reference)?.permissions().mode();
            assert_eq!(std::fs::metadata(&path)?.permissions().mode(), expected);
        }
        Ok(())
    }

    #[tokio::test]
    async fn if_unpacking_archive_fails_then_the_cache_entry_is_marked_pending()
    -> anyhow::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let cache = Cache::new(Some(temp_dir.path().to_owned())).await?;

        let fake_archive = b"Not a tarball!";

        let digest = ContentDigest::from_content(fake_archive);
        let bytes = Box::pin(stream::once(async {
            Ok(bytes::Bytes::from_static(fake_archive))
        }));

        unpack_archive_layer(&cache, bytes, &digest)
            .await
            .expect_err("unpack non-tar should fail");
        assert!(cache.data_file(&digest).is_ok());
        assert!(cache.is_archive_pending(&digest));

        Ok(())
    }

    #[tokio::test]
    async fn if_unpacking_archive_succeeds_then_the_cache_entry_is_not_marked_pending()
    -> anyhow::Result<()> {
        use tokio::io::AsyncWriteExt;

        let content = b"My asset".to_vec();
        let content_digest = ContentDigest::from_content(&content);

        let archive = {
            // This block constructs a tarball in memory
            let gz = async_compression::tokio::write::GzipEncoder::new(Vec::new());
            let mut builder = tokio_tar::Builder::new(gz);

            let mut header = tokio_tar::Header::new_gnu();
            header.set_size(content.len().try_into().unwrap());
            header.set_cksum();
            builder
                .append_data(
                    &mut header,
                    "biscuits",
                    tokio::io::BufReader::new(&content[..]),
                )
                .await?;

            builder.finish().await?;

            let mut archive = builder.into_inner().await?;
            archive.shutdown().await?;
            archive.into_inner()
        };

        let temp_dir = tempfile::tempdir()?;
        let cache = Cache::new(Some(temp_dir.path().to_owned())).await?;

        let digest = ContentDigest::from_content(&archive);
        let bytes = Box::pin(stream::once(async {
            Ok(bytes::Bytes::from_owner(archive))
        }));

        unpack_archive_layer(&cache, bytes, &digest)
            .await
            .expect("unpack tar should succeed");
        assert!(cache.data_file(&digest).is_ok());
        assert!(!cache.is_archive_pending(&digest));

        assert!(cache.data_file(&content_digest).is_ok());
        assert!(std::fs::read(cache.data_path(&content_digest))? == content);

        Ok(())
    }
}
