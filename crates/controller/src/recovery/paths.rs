use std::collections::BTreeMap;

use serde_json::Value;

use crate::domain::RemotePath;
use crate::persistence::AttemptRecord;

pub(super) fn submission_params(
    input: &RemotePath,
    output: &RemotePath,
) -> BTreeMap<String, Value> {
    BTreeMap::from([
        ("input".to_owned(), Value::String(input.as_str().to_owned())),
        (
            "output".to_owned(),
            Value::String(output.as_str().to_owned()),
        ),
    ])
}

/// The attempt's remote input and output paths, which `FinishUpload`
/// always records; `None` only for a corrupted row.
pub(super) fn remote_paths(attempt: &AttemptRecord) -> Option<(&RemotePath, &RemotePath)> {
    Some((
        attempt.attempt.remote_input_path.as_ref()?,
        attempt.attempt.remote_output_path.as_ref()?,
    ))
}
