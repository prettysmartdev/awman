//! Token input for work-server linking.
use crate::command::error::CommandError;
use std::io::Read;

pub fn read_token() -> Result<String, CommandError> {
    let mut token = String::new();
    std::io::stdin()
        .read_to_string(&mut token)
        .map_err(|e| CommandError::Other(e.to_string()))?;
    Ok(token.trim().to_string())
}
