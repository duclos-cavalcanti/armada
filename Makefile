# Armada — operator entry points.

.DEFAULT_GOAL := help

.PHONY: help install uninstall preflight run restart stop dashboard snapshot import

help:                            ## Show this help
	@awk 'BEGIN {FS = ":.*?## "} /^[a-zA-Z_-]+:.*?## / { printf "  \033[36m%-12s\033[0m %s\n", $$1, $$2 }' $(MAKEFILE_LIST)

install:                         ## Install the kit (agents, skills, Claude config) and fleetc onto PATH
	./install.sh

uninstall:                       ## Uninstall the kit and remove fleetc
	./install.sh --uninstall

preflight:                       ## Check the project's setup: runtime state, checkout, forge + tracker CLIs, tmux + claude
	@./fleet.sh preflight

run:                             ## Restart fleetd (see restart), then open its dashboard
	@./fleet.sh run

restart:                         ## Build fleetd + reinstall fleetc, (re)start fleetd in the background
	@./fleet.sh restart

stop:                            ## Stop the project's fleet daemon (waits up to 5s for it to exit)
	@./fleet.sh stop

dashboard:                       ## Build + run the TUI dashboard over the project (cargo run --release)
	@./fleet.sh dashboard

snapshot:                        ## Snapshot the project's ledger to projects/<name>/exports/<name>-<UTC stamp>.db (safe while running)
	@./fleet.sh snapshot

import:                          ## Restore a ledger snapshot: FILE=<snapshot> (the fleet must be stopped)
	@./fleet.sh import "$(FILE)"
