# File backed value

Simple lazily generated persistent values backed by TOML files, with an optional
recomputation interval.

## Example

```rust
use file_backed_value::FileBackedValue;
use serde::{Deserialize, Serialize};
use std::time::Duration;

#[derive(Deserialize, Serialize)]
struct Settings {
    theme: String,
}

let value = FileBackedValue::new_at("settings.toml", std::path::Path::new("/tmp"))
    .with_dirty_time(Duration::from_secs(60));

let settings = value.get_or_insert_with(|| Settings {
    theme: "dark".to_string(),
})?;
# Ok::<(), file_backed_value::FileBackedValueError>(())
```
