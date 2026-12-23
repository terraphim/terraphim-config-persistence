# Terraphim Settings Crate
The purpose of this crate is to provide per-device settings for the Terraphim AI. It uses twelf crate to merge settings from environment and settings file.
The logic of twelf crate Layer is to merge settings from enviroment and settings file.
User shall be able to override default settings without modify the code, by modifying either settings TERRAPHIM_SERVER_HOSTNAME in enviroment or modify value after "-" in settings file ./default/settings.toml.

Each deployment - desktop or server - has its own default settings file.
 The settings file is located in the default folder in the root of the project. The settings file is named settings.toml.
 The settings file is a TOML file with the following structure:

```toml
server_hostname = "127.0.0.1:8000"
api_endpoint = "http://localhost:8000/api"
initialized = "${TERRAPHIM_INITIALIZED:-false}"
default_data_path = "${TERRAPHIM_DATA_PATH:-~/.terraphim}"

# Storage (3.0.0, ADR-3756 revision 2): the plain-file store, shared by
# every Terraphim process on the host. `memory` is the other profile type a
# default build opens; `s3` needs the `s3` feature of terraphim_persistence.
[profiles.file]
type = "file"
root = "${TERRAPHIM_DATA_PATH:-~/.terraphim}/store"
```
one first start of the application, settings crate checks if the settings file exists.
If it does not exist, it will copy the settings file from the default folder to ~/.config/terraphim/settings.toml (on Mac and Linux).
