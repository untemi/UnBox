use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resolution {
    pub width: u32,
    pub height: u32,
}

impl Resolution {
    pub const DEFAULT: Self = Self {
        width: 1920,
        height: 1080,
    };

    pub fn new(width: u32, height: u32) -> Result<Self> {
        if !(1..=99_999).contains(&width) || !(1..=99_999).contains(&height) {
            return Err(Error::InvalidArgument(format!(
                "resolution {width}x{height} is out of range"
            )));
        }
        Ok(Self { width, height })
    }
}

impl FromStr for Resolution {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self> {
        let (width, height) = value
            .split_once('x')
            .ok_or_else(|| Error::InvalidArgument("resolution must be WIDTHxHEIGHT".into()))?;
        let width = width
            .parse::<u32>()
            .map_err(|_| Error::InvalidArgument("resolution width is not a number".into()))?;
        let height = height
            .parse::<u32>()
            .map_err(|_| Error::InvalidArgument("resolution height is not a number".into()))?;
        Self::new(width, height)
    }
}

impl fmt::Display for Resolution {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}x{}", self.width, self.height)
    }
}
