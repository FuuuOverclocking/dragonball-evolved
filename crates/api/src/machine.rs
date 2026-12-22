use api_macros::api_type;

#[api_type]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SetCpus(pub u32);

#[api_type]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SetMemoryMib(pub u32);
