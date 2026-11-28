# Installs a release build into PREFIX (default ~/.local). Build first (see README):
#   cargo build --release      (on Aurora: inside the gpui-kit-build toolbox)
# DESTDIR stages the install somewhere else; paths written into the files stay PREFIX-based.

APP_ID  := io.github.Isaac_Duarte.WhereGemma
PREFIX  ?= $(HOME)/.local
BIN     := $(PREFIX)/bin/where-gemma
SHARE   := $(DESTDIR)$(PREFIX)/share
SUBST   := sed -e 's|@BIN@|$(BIN)|g' -e 's|@APP_ID@|$(APP_ID)|g'

FILES := $(DESTDIR)$(BIN) \
	$(SHARE)/applications/$(APP_ID).desktop \
	$(SHARE)/icons/hicolor/scalable/apps/$(APP_ID).svg \
	$(SHARE)/icons/hicolor/symbolic/apps/$(APP_ID)-symbolic.svg \
	$(SHARE)/kio/servicemenus/where-gemma-similar.desktop \
	$(SHARE)/systemd/user/where-gemma.service

.PHONY: install uninstall

install:
	@test -x target/release/where-gemma || { echo "no target/release/where-gemma: build it first (see README)"; exit 1; }
	install -Dm755 target/release/where-gemma $(DESTDIR)$(BIN)
	install -d $(SHARE)/applications $(SHARE)/kio/servicemenus $(SHARE)/systemd/user
	$(SUBST) data/app.desktop.in > $(SHARE)/applications/$(APP_ID).desktop
	install -Dm644 data/where-gemma.svg $(SHARE)/icons/hicolor/scalable/apps/$(APP_ID).svg
	install -Dm644 data/where-gemma-symbolic.svg $(SHARE)/icons/hicolor/symbolic/apps/$(APP_ID)-symbolic.svg
	@# KF6 runs only executable service menus from the user's data dir.
	$(SUBST) data/servicemenu.desktop.in > $(SHARE)/kio/servicemenus/where-gemma-similar.desktop
	chmod 755 $(SHARE)/kio/servicemenus/where-gemma-similar.desktop
	$(SUBST) data/where-gemma.service.in > $(SHARE)/systemd/user/where-gemma.service
	@echo
	@echo "Installed. Start it now and at every login with:"
	@echo "  systemctl --user daemon-reload && systemctl --user enable --now where-gemma.service"

uninstall:
	@echo "If it's enabled, first run: systemctl --user disable --now where-gemma.service"
	rm -f $(FILES)
