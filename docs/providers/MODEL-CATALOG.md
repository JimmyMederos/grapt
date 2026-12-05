# Model catalog

Grapt ships a dated snapshot of the public [models.dev](https://models.dev)
catalog. It describes each model's context window, output limit, tools and
reasoning options. A profile keeps its own copy in `model-catalog.json`.

A released service also fetches `https://models.dev/api.json` in the
background when it starts, unless its copy is less than an hour old. Debug and
test builds never fetch it. It sends the last
validator, so an unchanged catalog costs one small reply, and it never delays
startup. The result is kept in the profile as `models-dev-cache.json`. A record
in it only adds a model the profile's catalog lacks, for a provider the
profile is connected to, and only when the record is one the model list can
use; a record the profile already has always wins. A changed catalog takes
effect in the running service at once. A failed fetch keeps the last cache,
and an unusable cache is replaced. Each start reports in the service log why
the cache adds less than it holds. A service that keeps running does not fetch
again until it restarts. The fetch honours proxy settings in the environment.

To stop the fetch, set `GRAPT_DISABLE_MODELS_FETCH=1` in the environment the
service starts in. To go back to the bundled snapshot, delete
`models-dev-cache.json` from the profile.
