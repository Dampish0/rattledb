//! The engine's own tests, through its public interface: SQL in, rows and
//! errors out. They live apart from `engine` so that a change to the engine
//! is proved once, not a second time together with its tests.
#[cfg(test)]
mod ahead;
#[cfg(test)]
mod catalog;
#[cfg(test)]
mod copies;
#[cfg(test)]
mod cursors;
#[cfg(test)]
mod databases;
#[cfg(test)]
mod extensions;
#[cfg(test)]
mod fills;
#[cfg(test)]
mod memory;
#[cfg(test)]
mod routines;
#[cfg(test)]
mod sequences;
#[cfg(test)]
mod snapshot;
#[cfg(test)]
mod sought;
#[cfg(test)]
mod spared;
#[cfg(test)]
mod steps;
#[cfg(test)]
mod sql_text;
#[cfg(test)]
mod strips;
#[cfg(test)]
mod times;
#[cfg(test)]
mod upgrade;
#[cfg(test)]
mod xml;
