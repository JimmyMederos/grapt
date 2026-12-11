use thiserror::Error;

#[derive(Debug, Error)]
pub(crate) enum McpImportError {
    #[error("{} exceeds the {limit}-byte import bound", path.display())]
    SourceTooLarge {
        path: std::path::PathBuf,
        limit: u64,
    },
    #[error("mcpServers must be an object")]
    McpServersNotObject,
    #[error("the source declares more than 256 MCP servers")]
    SourceServerLimit,
    #[error("entry must be an object")]
    EntryNotObject,
    #[error("transport is not supported")]
    UnsupportedTransport,
    #[error("type must be a string")]
    NonStringTransport,
    #[error("entry has both command and url")]
    AmbiguousTransport,
    #[error("stdio entry requires a command")]
    StdioEntryRequiresCommand,
    #[error("remote entry requires a url")]
    RemoteEntryRequiresUrl,
    #[error("entry requires a type")]
    EntryRequiresType,
    #[error("the sources declare more than 256 MCP servers")]
    CombinedServerLimit,
    #[error("server name is invalid")]
    ServerNameInvalid,
    #[error("command exceeds its argument bound")]
    CommandExceedsArgumentBound,
    #[error("remote url is invalid")]
    InvalidRemoteUrl(#[source] url::ParseError),
    #[error("remote url must use HTTP(S)")]
    UnsupportedRemoteUrlScheme,
    #[error("~/.codex/config.toml is not UTF-8 text")]
    NonUtf8CodexToml(#[source] std::str::Utf8Error),
    #[error("~/.codex/config.toml is not valid TOML")]
    InvalidCodexToml(#[source] toml::de::Error),
    #[error("mcp_servers must be a table")]
    McpServersNotTable,
    #[error("entry must be a table")]
    EntryNotTable,
    #[error("codex entry declares {0}, which the import does not support")]
    UnsupportedCodexEntryField(String),
    #[error("entry has neither command nor url")]
    EntryNeitherCommandNorUrl,
    #[error("enabled must be a boolean")]
    EnabledNotBoolean,
    #[error("cwd must be a string")]
    CwdNotString,
    #[error("cwd must not be empty")]
    CwdEmpty,
    #[error("cwd is not supported on a remote entry")]
    UnsupportedRemoteCwd,
    #[error("the source is not valid JSON")]
    InvalidJsonSource(#[source] serde_json::Error),
    #[error("the source is not a JSON object")]
    SourceNotJsonObject,
    #[error("{path_display}: {source_kind}", source_kind = .source.kind(), path_display = .path.display())]
    ReadSource {
        path: std::path::PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("{path_display} is not a regular file", path_display = .path.display())]
    NonregularSource { path: std::path::PathBuf },
    #[error("{0} must be a boolean")]
    ExpectedBoolean(String),
    #[error("{0} must be an array of strings")]
    ExpectedStringArray(String),
    #[error("{0} exceeds its argument bound")]
    ExceedsArgumentBound(String),
    #[error("args must be an array of strings")]
    ArgsNotStringArray,
    #[error("args exceeds its argument bound")]
    ArgsExceedsArgumentBound,
    #[error("{0} must be an object of strings")]
    ExpectedStringMap(String),
    #[error("{field} declares more than {limit} entries")]
    DeclaresMoreThanEntries { field: String, limit: usize },
    #[error("{0} has an invalid name")]
    InvalidName(String),
    #[error("{0} values must be strings")]
    ExpectedStringValues(String),
    #[error("{0} value is invalid")]
    ValueInvalid(String),
    #[error("environment values must be a table of strings")]
    EnvironmentNotStringTable,
    #[error("environment declares more than {0} entries")]
    EnvironmentDeclaresMoreThanEntries(usize),
    #[error("environment has an invalid name")]
    EnvironmentInvalidName,
    #[error("environment values must be strings")]
    EnvironmentValuesNotStrings,
    #[error("environment value is invalid")]
    EnvironmentValueInvalid,
}

#[cfg(test)]
impl From<McpImportError> for String {
    fn from(error: McpImportError) -> Self {
        error.to_string()
    }
}
