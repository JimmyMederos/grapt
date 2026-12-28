//! Request settings shared by all attempts in one execution. The service
//! environment is captured with the provider generation. File origins are
//! established later, when the session directory is known.
use crate::ConfigValue;
use grapt_types::request_cache::{
    ContextCompilerMode, InvalidContextCompilerMode, CONTEXT_COMPILER_ENV,
};
use grapt_types::tool_lens::{InvalidLensSelection, LensSelection, TOOL_LENS_ENV};
use std::ffi::OsStr;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RequestPolicy {
    pub tool_lens: LensSelection,
    /// Defaults to the compiler unless a file or environment override selects off or baseline.
    pub context_compiler: ContextCompilerMode,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RequestOverrides {
    lens: Option<LensSelection>,
    compiler: Option<ContextCompilerMode>,
}

#[derive(Debug, thiserror::Error)]
pub enum InvalidRequestSetting {
    #[error("{name}: {source}")]
    Lens {
        name: &'static str,
        source: InvalidLensSelection,
    },
    #[error("{name}: {source}")]
    Compiler {
        name: &'static str,
        source: InvalidContextCompilerMode,
    },
}

#[derive(Debug, thiserror::Error)]
#[error("{source} in {path}")]
pub struct InvalidRequestDocument {
    pub path: String,
    pub source: InvalidRequestSetting,
}

impl RequestOverrides {
    /// The CLI supplies explicit settings in its private child's environment.
    /// Keep absence distinct from an explicit default such as `auto`.
    pub fn from_environment(
        lens: Option<&OsStr>,
        compiler: Option<&OsStr>,
    ) -> Result<Self, InvalidRequestSetting> {
        let lens = lens
            .map(|raw| raw.to_str().ok_or(InvalidLensSelection)?.parse())
            .transpose()
            .map_err(|source| InvalidRequestSetting::Lens {
                name: TOOL_LENS_ENV,
                source,
            })?;
        let compiler = compiler
            .map(|raw| {
                ContextCompilerMode::parse_env(Some(
                    raw.to_str().ok_or(InvalidContextCompilerMode)?,
                ))
            })
            .transpose()
            .map_err(|source| InvalidRequestSetting::Compiler {
                name: CONTEXT_COMPILER_ENV,
                source,
            })?;
        Ok(Self { lens, compiler })
    }

    /// Validate every user-owned contribution, including shadowed ones.
    pub fn resolve<'a>(
        self,
        user_documents: impl IntoIterator<Item = (&'a str, &'a ConfigValue)>,
    ) -> Result<RequestPolicy, InvalidRequestDocument> {
        let mut policy = RequestPolicy::default();
        for (path, document) in user_documents {
            policy
                .apply(document)
                .map_err(|source| InvalidRequestDocument {
                    path: path.to_owned(),
                    source,
                })?;
        }
        Ok(RequestPolicy {
            tool_lens: self.lens.unwrap_or(policy.tool_lens),
            context_compiler: self.compiler.unwrap_or(policy.context_compiler),
        })
    }
}

impl RequestPolicy {
    fn apply(&mut self, document: &ConfigValue) -> Result<(), InvalidRequestSetting> {
        let ConfigValue::Object(entries) = document else {
            return Ok(());
        };
        for (key, value) in entries {
            let raw = value.value().as_str();
            match key.value().as_str() {
                "tool_lens" => {
                    self.tool_lens = raw
                        .ok_or(InvalidLensSelection)
                        .and_then(str::parse)
                        .map_err(|source| InvalidRequestSetting::Lens {
                            name: "tool_lens",
                            source,
                        })?
                }
                "context_compiler" => {
                    self.context_compiler = raw
                        .ok_or(InvalidContextCompilerMode)
                        .and_then(ContextCompilerMode::parse_setting)
                        .map_err(|source| InvalidRequestSetting::Compiler {
                            name: "context_compiler",
                            source,
                        })?
                }
                _ => {}
            }
        }
        Ok(())
    }
}
