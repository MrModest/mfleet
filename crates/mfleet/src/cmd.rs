pub mod connector;
pub mod service;

#[derive(Clone, Copy, Debug)]
#[repr(u8)]
pub(crate) enum Failure {
    Operation = 1,
    Usage = 2,
    Config = 3,
    Connection = 4,
    Authorization = 5,
}

pub(crate) type CliResult<T> = Result<T, (Failure, anyhow::Error)>;

pub(crate) trait ResultExt<T> {
    fn code(self, failure: Failure) -> CliResult<T>;
}

impl<T, E: Into<anyhow::Error>> ResultExt<T> for Result<T, E> {
    fn code(self, failure: Failure) -> CliResult<T> {
        self.map_err(|error| (failure, error.into()))
    }
}
