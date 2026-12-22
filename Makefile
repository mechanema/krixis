# SPDX-FileCopyrightText: Copyright (C) Nicolas Lamirault <nicolas.lamirault@gmail.com>
# SPDX-License-Identifier: Apache-2.0

BANNER = K R I X I S

SHELL = /bin/bash -o pipefail

DIR = $(shell pwd)

# The crates that docs/specification.md, section 4 "Workspace", targets at Wasm, alone or with native.
WASM_TARGET = wasm32-unknown-unknown
WASM_CRATES = krixis-core krixis-policy krixis-decider krixis-agent krixis-orchestrator krixis-sandbox-client krixis-ingress krixis-worker krixis-website

# The one version of wrangler that the repository uses: the how-to guides run `npx wrangler@4.170.0`, and the
# wrangler.jsonc files are checked against its configuration schema. Change them together.
WRANGLER_VERSION = 4.170.0

# Colors for terminal output
NO_COLOR=\033[0m
OK_COLOR=\033[32;01m
ERROR_COLOR=\033[31;01m
WARN_COLOR=\033[33;01m
INFO_COLOR=\033[36m
WHITE_COLOR=\033[1m
MAKE_COLOR=\033[33;01m%-20s\033[0m

.DEFAULT_GOAL := help

# Define common messages
# OK=[✅]
# KO=[🔴]
# WARN=[⚠️]
# INFO=[🔵]
OK=[🟢]
KO=[🔴]
WARN=[🟠]
INFO=[🔵]


.PHONY: help
help:
	@echo -e "$(OK_COLOR)      $(BANNER)$(NO_COLOR)"
	@echo "------------------------------------------------------------------"
	@echo ""
	@awk 'BEGIN {FS = ":.*##"; printf "Usage: make ${INFO_COLOR}<target>${NO_COLOR}\n"} /^[a-zA-Z_-]+:.*?##/ { printf "  ${INFO_COLOR}%-25s${NO_COLOR} %s\n", $$1, $$2 } /^##@/ { printf "\n${WHITE_COLOR}%s${NO_COLOR}\n", substr($$0, 5) } ' $(MAKEFILE_LIST)
	@echo ""

guard-%:
	@if [ "${${*}}" = "" ]; then \
		echo -e "$(ERROR_COLOR)Environment variable $* not set$(NO_COLOR)"; \
		exit 1; \
	fi

check-%:
	@if $$(hash $* 2> /dev/null); then \
		echo -e "$(OK_COLOR)$(OK)$(NO_COLOR) $*"; \
	else \
		echo -e "$(ERROR_COLOR)$(KO)$(NO_COLOR) $*"; \
	fi

.PHONY: clean
clean: ## Clean project
	@echo -e "$(INFO)$(INFO_COLOR)[Clean] Processing $(NO_COLOR)"
	@cargo clean

##@ Development

.PHONY: build
build: ## Build every crate of the workspace
	@echo -e "$(INFO)$(INFO_COLOR)[Build] Processing $(NO_COLOR)"
	@cargo build --workspace

.PHONY: test
test: ## Run the tests of every crate of the workspace
	@echo -e "$(INFO)$(INFO_COLOR)[Test] Processing $(NO_COLOR)"
	@cargo test --workspace --all-features

.PHONY: lint
lint: ## Check formatting and run clippy on the workspace (warnings as errors)
	@echo -e "$(INFO)$(INFO_COLOR)[Lint] Processing $(NO_COLOR)"
	@cargo fmt --all -- --check
	@cargo clippy --workspace --all-targets --all-features -- -D warnings

.PHONY: wasm-check
wasm-check: ## Check the Wasm crates on wasm32-unknown-unknown (rustup target add wasm32-unknown-unknown)
	@echo -e "$(INFO)$(INFO_COLOR)[Wasm] Checking $(WASM_CRATES) $(NO_COLOR)"
	@cargo check --target $(WASM_TARGET) $(addprefix --package ,$(WASM_CRATES))

.PHONY: wasm-deps
wasm-deps: ## Fail when a Wasm crate depends on a regex engine, a YAML parser or a full HTTP client
	@echo -e "$(INFO)$(INFO_COLOR)[Wasm] Checking the dependencies of $(WASM_CRATES) $(NO_COLOR)"
	@hack/wasm-deps.sh $(WASM_CRATES)

.PHONY: wasm-size
wasm-size: ## Build the Workers as wrangler.jsonc does and check their size against the budget
	@echo -e "$(INFO)$(INFO_COLOR)[Wasm] Measuring the Workers $(NO_COLOR)"
	@hack/wasm-size.sh

.PHONY: rubrics
rubrics: ## Validate rubrics/*.yaml and compile them to rubrics/*.json
	@echo -e "$(INFO)$(INFO_COLOR)[Rubrics] Compiling $(NO_COLOR)"
	@cargo run --quiet --package krixis-rubrics -- rubrics

.PHONY: fmt
fmt: ## Format the code
	@echo -e "$(INFO)$(INFO_COLOR)[Fmt] Processing $(NO_COLOR)"
	@cargo fmt --all

.PHONY: run
run: ## Run the krixis binary (pass arguments with ARGS="...")
	@echo -e "$(INFO)$(INFO_COLOR)[Run] Processing $(NO_COLOR)"
	@cargo run --package krixis -- $(ARGS)

##@ Website

.PHONY: website-run
website-run: ## Serve the website with the local server on http://127.0.0.1:4321
	@echo -e "$(INFO)$(INFO_COLOR)[Website] Serving on http://127.0.0.1:4321 $(NO_COLOR)"
	@cargo run --package krixis-website

.PHONY: website-dev
website-dev: ## Build the website Worker and serve it with wrangler dev on http://localhost:8787 (needs Node.js)
	@echo -e "$(INFO)$(INFO_COLOR)[Website] Serving the Worker with wrangler $(WRANGLER_VERSION) $(NO_COLOR)"
	@cd crates/krixis-website && npx --yes wrangler@$(WRANGLER_VERSION) dev

##@ Quality

.PHONY: prek
prek: ## Run the prek hooks on all files
	@echo -e "$(INFO)$(INFO_COLOR)[Prek] Running prek hooks $(NO_COLOR)"
	@prek run -a
