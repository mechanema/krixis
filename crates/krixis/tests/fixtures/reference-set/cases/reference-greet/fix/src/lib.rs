// SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The repository of the reference set of the tests of Krixis.

/// Adds two numbers.
#[must_use]
pub fn add(left: u64, right: u64) -> u64 {
    left + right
}

/// Greets `name`.
#[must_use]
pub fn greet(name: &str) -> String {
    format!("Hello, {name}!")
}

#[cfg(test)]
mod tests {
    use super::{add, greet};

    #[test]
    fn add_sums_two_numbers() {
        assert_eq!(add(2, 3), 5);
    }

    #[test]
    fn greet_names_the_person() {
        assert_eq!(greet("Ada"), "Hello, Ada!");
    }
}
