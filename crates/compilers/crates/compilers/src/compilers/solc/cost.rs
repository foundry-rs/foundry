//! Estimates of what solc spends on each contract, which balance the parts of a split input.

use crate::{parse_one_source, resolver::parse::library_is_inlined};
use foundry_compilers_artifacts::{SolcInput, output_selection::CompileCost};
use solar::parse::ast::{ContractKind, ItemKind};
use std::collections::{HashMap, HashSet};

/// What the estimate needs to know about a contract.
struct ContractInfo {
    name: String,
    bases: Vec<String>,
    /// The length of the definition in bytes.
    len: usize,
    /// Whether the contract is worth weighing. solc generates no code for abstract contracts and
    /// interfaces, and only a stub for inlined libraries.
    is_costly: bool,
}

/// Estimates what it costs to compile every source file of `input`, see [`SolcInput::split`].
///
/// solc spends most of its time on generating and optimizing code, and a contract's code can
/// include everything it inherits. A contract therefore costs the length of its own definition and
/// of all its bases, while contracts with little or no code of their own, such as interfaces, cost
/// nothing. The length of a file says little about this: a few lines that derive ten test contracts
/// from a large base cost ten times the base.
///
/// Without outputs that require code, such as for an ABI, only the analysis is left, and files cost
/// their length.
pub(super) fn compile_costs(input: &SolcInput) -> Vec<(String, CompileCost)> {
    if !input.settings.output_selection.requires_codegen() {
        return input
            .sources
            .iter()
            .map(|(path, source)| {
                (path.display().to_string(), CompileCost::File(source.content.len()))
            })
            .collect();
    }

    // Not in parallel: a thread that waits for the others could pick up another input's solc run
    // from the same pool, which takes much longer than parsing.
    let files = input
        .sources
        .iter()
        .map(|(path, source)| {
            let contracts = parse_one_source(&source.content, path, |_, ast| {
                ast.items
                    .iter()
                    .filter_map(|item| {
                        let ItemKind::Contract(contract) = &item.kind else { return None };
                        Some(ContractInfo {
                            name: contract.name.to_string(),
                            bases: contract
                                .bases
                                .iter()
                                .map(|base| base.name.last().to_string())
                                .collect(),
                            len: item.span.to_range().len(),
                            is_costly: match contract.kind {
                                ContractKind::Contract => true,
                                ContractKind::Library => !library_is_inlined(contract),
                                ContractKind::AbstractContract | ContractKind::Interface => false,
                            },
                        })
                    })
                    .collect::<Vec<_>>()
            });
            (path.display().to_string(), source.content.len(), contracts.ok())
        })
        .collect::<Vec<_>>();

    // Bases are looked up by name alone. Missing one that is imported under an alias, or picking
    // another contract of the same name, only makes the parts less balanced.
    let by_name = files
        .iter()
        .flat_map(|(_, _, contracts)| contracts.iter().flatten())
        .map(|contract| (contract.name.as_str(), contract))
        .collect::<HashMap<_, _>>();
    let cost = |contract: &ContractInfo| {
        if !contract.is_costly {
            return 0;
        }
        let mut cost = contract.len;
        let mut seen = HashSet::new();
        let mut bases = contract.bases.iter().collect::<Vec<_>>();
        while let Some(base) = bases.pop() {
            if seen.insert(base)
                && let Some(base) = by_name.get(base.as_str())
            {
                cost += base.len;
                bases.extend(&base.bases);
            }
        }
        cost
    };

    files
        .iter()
        .map(|(file, len, contracts)| {
            let cost = match contracts {
                Some(contracts) => CompileCost::Contracts(
                    contracts
                        .iter()
                        .map(|contract| (contract.name.clone(), cost(contract)))
                        .collect(),
                ),
                None => CompileCost::File(*len),
            };
            (file.clone(), cost)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use foundry_compilers_artifacts::{Source, output_selection::OutputSelection};
    use std::path::PathBuf;

    #[test]
    fn costs_follow_inheritance_across_files() {
        let base = "abstract contract Base { uint256 public value; }";
        let one = "contract One is Base { uint256 public one; }";
        let two = "contract Two is One, Lib.Base { uint256 public two; }";
        let inlined = "library Inlined { function f() internal {} }";
        let linked = "library Linked { function f() external {} }";
        let sources = [
            ("Base.sol", format!("{base}\ninterface IBase {{ function value() external; }}")),
            ("Derived.sol", format!("import \"./Base.sol\";\n{one}\n{two}")),
            ("Libraries.sol", format!("{inlined}\n{linked}")),
            ("Broken.sol", "contract {".to_string()),
        ]
        .into_iter()
        .map(|(path, content)| (PathBuf::from(path), Source::new(content)))
        .collect();
        let mut input = SolcInput { sources, ..Default::default() };

        let contracts = |costs: &[(&str, usize)]| {
            CompileCost::Contracts(
                costs.iter().map(|(name, cost)| (name.to_string(), *cost)).collect(),
            )
        };
        assert_eq!(
            compile_costs(&input),
            [
                ("Base.sol", contracts(&[("Base", 0), ("IBase", 0)])),
                ("Broken.sol", CompileCost::File("contract {".len())),
                (
                    "Derived.sol",
                    // `Base` counts once for `Two`, which inherits it twice, by a qualified name.
                    contracts(&[
                        ("One", one.len() + base.len()),
                        ("Two", two.len() + one.len() + base.len()),
                    ]),
                ),
                ("Libraries.sol", contracts(&[("Inlined", 0), ("Linked", linked.len())])),
            ]
            .map(|(file, cost)| (file.to_string(), cost))
        );

        input.settings.output_selection =
            OutputSelection::common_output_selection(["abi".to_string()]);
        assert_eq!(
            compile_costs(&input),
            input
                .sources
                .iter()
                .map(|(path, source)| (
                    path.display().to_string(),
                    CompileCost::File(source.content.len())
                ))
                .collect::<Vec<_>>()
        );
    }

    // The sources of the `can_compile_split_output_selection` integration tests, which compare the
    // merged parts with the whole input and would also pass if the file stayed in one part.
    #[test]
    fn contracts_of_expensive_file_land_in_different_parts() {
        let shared = "library Shared {
            function id(uint256 x) internal pure returns (uint256) { uint256 unused; return x; }
        }";
        let [c0, c1] = [0, 1].map(|i| {
            format!(
                "import \"./Shared.sol\";
                contract C{i} {{
                    function f() public pure returns (uint256) {{ return Shared.id({i}); }}
                }}"
            )
        });
        let derived = (0..4)
            .map(|i| {
                format!(
                    "contract D{i} is Base {{
                        function g() public pure returns (uint256) {{ return {i}; }}
                    }}\n"
                )
            })
            .collect::<String>();
        let derived = format!("contract Base {{ uint256 public value; }}\n{derived}");
        let sources = [
            ("Shared.sol", shared.to_string()),
            ("C0.sol", c0),
            ("C1.sol", c1),
            ("Derived.sol", derived),
        ]
        .into_iter()
        .map(|(path, content)| (PathBuf::from(path), Source::new(content)))
        .collect();
        let mut input = SolcInput { sources, ..Default::default() };
        input.settings.output_selection = OutputSelection::default_output_selection();

        let parts = input.split(compile_costs(&input), 4).unwrap();
        let selecting_derived = parts
            .iter()
            .filter(|part| part.settings.output_selection.0.contains_key("Derived.sol"))
            .count();
        assert!(selecting_derived > 1, "{parts:?}");
    }
}
