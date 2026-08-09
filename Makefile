# instance-setup -- build, install, release.
#
# Cargo builds and tests; this file covers the packaging chore cargo does not:
# a DESTDIR install of the binary, units and man pages, and a reproducible
# tarball. `make help` lists the targets.
#
# Copied from flagger's, per PLAN.md section 6 -- NAME and MANPAGES adjusted,
# the rules.d install dropped (this project ships no rule files), the rest
# verbatim. Keep it that way: a divergence here is a divergence every sibling
# repo then has to reason about.
#
# The version comes from Cargo.toml -- the same string the binary's --version
# reports -- so `version-check` can prove the two have not drifted.

NAME    := instance-setup
VERSION := $(shell sed -n 's/^version = "\([^"]*\)"/\1/p' Cargo.toml | head -1)

PREFIX   ?= /usr
BINDIR   ?= $(PREFIX)/bin
UNITDIR  ?= $(PREFIX)/lib/systemd/system
MANDIR   ?= $(PREFIX)/share/man
DOCDIR   ?= $(PREFIX)/share/doc/$(NAME)
# The stock sshd_config Includes this directory. See sshd/ and DESIGN.md 8.4.
SSHDCONFDIR ?= /etc/ssh/sshd_config.d

CARGO   ?= cargo
INSTALL ?= install
# Only needed to *regenerate* man pages, never to build or install them.
MD2MAN       ?= pandoc
# `-smart` off: pandoc otherwise turns the `--` this project uses in prose
# into a typographic en-dash, which reaches the rendered page as non-ASCII
# text. PLAN.md section 11 is ASCII-only including output, and flagger's
# committed pages carry no en-dashes either. The one deliberate divergence
# from flagger's Makefile.
MD2MAN_FLAGS ?= -s -t man -f markdown-smart
DISTDIR ?= dist
TARBALL := $(DISTDIR)/$(NAME)-$(VERSION).tar.zst

MANPAGES := man/instance-setup.8 man/cloud-config.5

.PHONY: all build test clippy clean install man man-check man-read version version-check \
        dist distcheck help

all: build

build:
	$(CARGO) build --release

test:
	$(CARGO) test

clippy:
	$(CARGO) clippy --all-targets -- -D warnings

clean:
	$(CARGO) clean
	rm -rf $(DISTDIR)

# --- man pages --------------------------------------------------------------
#
# Authored in markdown, and the rendered roff is committed alongside it. So
# building, testing and packaging instance-setup need no markdown converter at
# all -- only whoever edits a page does, and only then.
#
# The converter is deliberately not pinned to one tool; see flagger's Makefile
# for the comparison of pandoc / go-md2man / mandown, which applies unchanged.
# Whichever is used, check the result: `make man-check` and `make man-read`.
#
# The pages arrive at M7. Until then MANPAGES names files that do not exist,
# and every target below tolerates that rather than failing a fresh checkout.

man:
	@command -v $(MD2MAN) >/dev/null 2>&1 || { \
		echo "$(MD2MAN) not found. It is only needed to regenerate man pages;" >&2; \
		echo "the rendered pages are committed, so builds do not require it." >&2; \
		exit 1; }
	@for p in $(MANPAGES); do \
		test -f "$$p.md" || continue; \
		echo "$(MD2MAN) $$p.md -> $$p"; \
		if [ "$(MD2MAN)" = "go-md2man" ]; then \
			$(MD2MAN) -in $$p.md -out $$p || exit 1; \
		else \
			$(MD2MAN) $(MD2MAN_FLAGS) $$p.md -o $$p || exit 1; \
		fi; \
	done

# Fail if the committed roff no longer matches the markdown it came from --
# the failure mode of committing generated files is forgetting to regenerate.
man-check:
	@command -v $(MD2MAN) >/dev/null 2>&1 || { echo "skipping: $(MD2MAN) not found"; exit 0; }
	@tmp=$$(mktemp -d) || exit 1; \
	trap 'rm -rf "$$tmp"' EXIT; \
	for p in $(MANPAGES); do \
		test -f "$$p.md" || continue; \
		$(MD2MAN) $(MD2MAN_FLAGS) $$p.md -o "$$tmp/$$(basename $$p)" || exit 1; \
		diff -u "$$p" "$$tmp/$$(basename $$p)" || { \
			echo "$$p is stale; run: make man" >&2; exit 1; }; \
	done; \
	echo "man pages are in sync with their markdown"

# Read them before shipping them.
man-read:
	@for p in $(MANPAGES); do test -f "$$p" || continue; man -l $$p || exit 1; done

# --- install ----------------------------------------------------------------
#
# Units and man pages are installed only once they exist, so this target stays
# usable while the tree is still being built out.

install: build
	$(INSTALL) -D -m 0755 target/release/$(NAME) $(DESTDIR)$(BINDIR)/$(NAME)
	$(INSTALL) -D -m 0644 COPYING $(DESTDIR)$(DOCDIR)/COPYING
	@test -f README.md && \
		$(INSTALL) -D -m 0644 README.md $(DESTDIR)$(DOCDIR)/README.md || true
	@for f in systemd/*.service; do \
		test -e "$$f" || continue; \
		$(INSTALL) -D -m 0644 "$$f" $(DESTDIR)$(UNITDIR)/$${f#systemd/} || exit 1; \
	done
	@for f in sshd/*.conf; do \
		test -e "$$f" || continue; \
		$(INSTALL) -D -m 0644 "$$f" $(DESTDIR)$(SSHDCONFDIR)/$${f#sshd/} || exit 1; \
	done
	@for f in man/*.[0-9]; do \
		test -e "$$f" || continue; \
		sec=$${f##*.}; \
		$(INSTALL) -D -m 0644 "$$f" \
			$(DESTDIR)$(MANDIR)/man$$sec/$${f#man/} || exit 1; \
	done

# --- release ----------------------------------------------------------------

version:
	@echo $(VERSION)

version-check: build
	@got=$$(./target/release/$(NAME) --version); \
	want="$(NAME) $(VERSION)"; \
	if [ "$$got" != "$$want" ]; then \
		echo "version mismatch: manifest says '$$want', binary says '$$got'" >&2; \
		exit 1; \
	fi; \
	echo "$$got"

# git archive, so the tarball is exactly the committed tree and is byte-identical
# for anyone re-rolling it from the same commit.
dist: $(TARBALL)

$(TARBALL): FORCE
	@git diff --quiet && git diff --cached --quiet \
		|| echo "warning: tree is dirty; archiving HEAD, not the working tree" >&2
	@mkdir -p $(DISTDIR)
	git archive --format=tar --prefix=$(NAME)-$(VERSION)/ HEAD | zstd -19 -T0 -f -o $@
	cd $(DISTDIR) && sha256sum $(notdir $@) > $(notdir $@).sha256
	@echo "wrote $@"

# Prove the tarball is self-sufficient: unpack it elsewhere and run the suite.
distcheck: dist
	@tmp=$$(mktemp -d) || exit 1; \
	trap 'rm -rf "$$tmp"' EXIT; \
	tar -C "$$tmp" -xf $(TARBALL) || exit 1; \
	$(MAKE) -C "$$tmp/$(NAME)-$(VERSION)" test || exit 1; \
	echo "distcheck ok: $(TARBALL)"

FORCE:

help:
	@echo "instance-setup $(VERSION)"
	@echo
	@echo "  build          cargo build --release"
	@echo "  test           cargo test"
	@echo "  clippy         lint, warnings as errors"
	@echo "  install        DESTDIR/PREFIX install: binary, units, sshd drop-in, man"
	@echo "  man            regenerate man pages from markdown (maintainer only)"
	@echo "  man-check      fail if the committed roff is stale"
	@echo "  man-read       page through each rendered page"
	@echo "  version        print the manifest version"
	@echo "  version-check  assert the built binary agrees with the manifest"
	@echo "  dist           $(TARBALL) + .sha256"
	@echo "  distcheck      unpack the tarball elsewhere and run the suite"
	@echo "  clean          cargo clean, remove $(DISTDIR)/"
