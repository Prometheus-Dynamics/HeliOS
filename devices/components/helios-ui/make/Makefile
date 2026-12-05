# Atlas's web UI, built from apps/desktop of the Atlas commit at $(DEPS)/atlas into $(OUT)/share/helios-ui.
# Gaia builder "make", two targets, one per step:
#   fetch  the prefetch, the only step with the network: the packages bun.lock names, as node_modules. No
#          install scripts run and bun's own cache stays in the work directory, so the same lock gives the
#          same tree (the product's gaia.lock holds its digest).
#   build  offline: `bun run build:web` (vite) with that node_modules.
APP := /work/build/app

fetch:
	mkdir -p $(APP) $(OUT)
	cp $(DEPS)/atlas/package.json $(DEPS)/atlas/bun.lock $(APP)/
	cd $(APP) && bun install --frozen-lockfile --ignore-scripts --no-progress --cache-dir /work/build/bun-cache
	rm -rf $(APP)/node_modules/.cache
	cp -a $(APP)/node_modules $(OUT)/node_modules

build:
	mkdir -p $(APP) $(OUT)/share
	cp -r $(DEPS)/atlas/. $(APP)/
	cp -a $(DEPS)/prefetch/node_modules $(APP)/node_modules
	chmod -R u+w $(APP)
	cd $(APP) && bun run build:web
	cp -r $(APP)/dist-web $(OUT)/share/helios-ui

.PHONY: fetch build
