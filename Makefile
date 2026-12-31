# Agent Hub — atajos del repositorio

SHELL := /bin/bash
.SHELLFLAGS := -eu -o pipefail -c
.DEFAULT_GOAL := help

.PHONY: help install install-app dev reference test lint typecheck build package dist clean

help: ## muestra esta ayuda
	@grep -E '^[a-zA-Z0-9_-]+:.*?## .*$$' $(MAKEFILE_LIST) | sort | awk 'BEGIN {FS = ":.*?## "}; {printf "  %-14s %s\n", $$1, $$2}'

install: ## instala exactamente lo fijado en package-lock.json
	npm ci

dev: ## compila y abre la aplicación, sin optimizar
	npm run dev

reference: ## la versión en TypeScript con la que comparan las pruebas, compilada en .reference
	npm run reference

test: ## las pruebas de Rust y las de la interfaz
	npm test
	cd rust && cargo test --workspace --all-features --no-fail-fast

lint: ## ESLint, el formato de Rust y clippy
	npm run lint
	cd rust && cargo fmt --check && cargo clippy --workspace --all-targets --all-features -- -D warnings

typecheck: ## TypeScript estricto de la interfaz
	npm run typecheck

build: ## compila la interfaz
	npm run build

package: ## la aplicación sin instalador para esta máquina (release/<plataforma>/)
	npm run package

dist: ## instaladores para esta plataforma (dmg, exe, AppImage/deb) en release/
	npm run dist

install-app: ## empaqueta e instala Agent Hub en /Applications (macOS); SKIP_PACKAGE=1 reutiliza release/
	bash scripts/install-macos.sh

clean: ## elimina artefactos generados
	npm run clean
