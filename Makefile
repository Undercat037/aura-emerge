BIN := target/release/aura-emerge
VERSION := $(shell grep '^version' Cargo.toml | head -1 | sed 's/version = "\(.*\)"/\1/')

.PHONY: build test install uninstall clean completions man git push all deny deltainst

build:
	cargo build --release

test: deny
	cargo test --release

git:
	git add .
	git commit -m "v$(VERSION) update"

push: git
	git push origin main --follow-tags

uninstall:
	sudo AE_SHIM_SRC=$(CURDIR)/misc bash misc/eselect-shim.sh remove
	sudo rm -f /usr/bin/emerge /usr/bin/portageq

clean:
	cargo clean

# eselect shim is skipped when a real eselect (ae-eselect) is installed
link:
	sudo ln -sfn /usr/bin/emerge /usr/bin/portageq
	sudo AE_SHIM_SRC=$(CURDIR)/misc bash misc/eselect-shim.sh install

completions:
	$(BIN) --gen-completions bash | sudo tee /usr/share/bash-completion/completions/emerge > /dev/null
	$(BIN) --gen-completions zsh | sudo tee /usr/share/zsh/site-functions/_emerge > /dev/null
	$(BIN) --gen-completions fish | sudo tee /usr/share/fish/vendor_completions.d/emerge.fish > /dev/null

man:
	$(BIN) --gen-manpage | sudo tee /usr/share/man/man1/emerge.1 > /dev/null

install: build completions man
	sudo install -m755 -o root -g root $(BIN) /usr/bin/emerge
	sudo install -Dm644 misc/ae-repos.conf /etc/portage/ae-repos.conf
	make link

deltainst:
	RUSTFLAGS="-C target-cpu=znver3 -C opt-level=3 -C codegen-units=1 -C target-feature=+avx2,+fma,+bmi1,+bmi2,+aes,+sha,+sse4.2,+popcnt,+vaes,+vpclmulqdq,+movbe,+f16c" cargo build --release
	$(BIN) --gen-completions bash | sudo tee /usr/share/bash-completion/completions/emerge > /dev/null
	$(BIN) --gen-completions fish | sudo tee /usr/share/fish/vendor_completions.d/emerge.fish > /dev/null
	$(BIN) --gen-manpage | sudo tee /usr/share/man/man1/emerge.1 > /dev/null
	sudo install -m755 -o root -g root $(BIN) /usr/bin/emerge

deny:
	cargo deny check -A parse-error

all: install
