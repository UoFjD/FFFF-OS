WORK ?= $(CURDIR)/..
BUILD ?= $(CURDIR)/build
CAPSTONE_INCLUDE ?= /usr/include
CAPSTONE_LIB ?= -l:libcapstone.so.5
CXXFLAGS ?= -O2 -Wall -Wextra -Werror

.PHONY: all test
all: $(BUILD)/aot
$(BUILD)/aot: $(wildcard src/*.cpp src/*.hpp runtime/*.h)
	mkdir -p $(BUILD)
	$(CXX) $(CPPFLAGS) $(CXXFLAGS) -std=c++17 -I$(CAPSTONE_INCLUDE) $(wildcard src/*.cpp) $(LDFLAGS) $(CAPSTONE_LIB) -o $@
test: all test-memory
	WORK="$(WORK)" BUILD="$(BUILD)" CROSS="$(CROSS)" tests/run.sh

RV_CROSS ?= riscv64-buildroot-linux-gnu-
RV_ENV = env -i PATH=/usr/bin:/bin HOME=/tmp
RV_SYSROOT ?= $(shell "$(RV_CROSS)gcc" -print-sysroot)
PIE_OUT ?= $(BUILD)/factorio-rv64
PIE_FLAGS ?=
QEMU_ARM ?= qemu-aarch64
QEMU_RV ?= qemu-riscv64
ARM_SYSROOT ?= /usr/aarch64-linux-gnu
ARM_CROSS ?= aarch64-linux-gnu-
CROSS ?= $(ARM_CROSS)

.PHONY: pie test-pie test-register-cache test-eager-flags test-block-layout
MEMFLAGS = -O3 -march=rv64gc_zba_zbb_zbs_zicond -mabi=lp64d -mstrict-align -fno-tree-loop-distribute-patterns
# Preserve guest-cached registers, the state pointer, NZCV and the alternate return link (x5).
MEM_FIXED = $(addprefix -ffixed-x,5 8 9 16 17 18 19 20 21 22 23 24 25 26 27 28 29 30)
$(BUILD)/mem_zbb.o: runtime/mem_zbb.c runtime/mem_zbb.h Makefile
	mkdir -p "$(BUILD)"
	"$(RV_CROSS)gcc" $(MEMFLAGS) $(MEM_FIXED) -fno-stack-protector -Wall -Wextra -Werror -c $< -o "$@"

.PHONY: test-memory
test-memory: $(BUILD)/mem_zbb.o
	"$(RV_CROSS)gcc" $(MEMFLAGS) -Wall -Wextra -Werror tests/mem_zbb.c "$<" -o "$(BUILD)/test-memory"
	$(RV_ENV) "$(QEMU_RV)" -L "$(RV_SYSROOT)" \
	    -cpu rv64,zba=true,zbb=true,zbs=true,zicond=true "$(BUILD)/test-memory"

pie: all $(BUILD)/mem_zbb.o
	test -n "$(PIE_IN)"
	"$(BUILD)/aot" pie "$(PIE_IN)" "$(BUILD)" $(PIE_FLAGS)
	cd "$(BUILD)" && "$(RV_CROSS)gcc" -std=c11 -O3 -march=rv64gc_zba_zbb_zbs_zicond -mabi=lp64d -fno-stack-protector -Wall -Wextra -Werror -no-pie \
	    -Wl,--dynamic-linker="$(RV_SYSROOT)/lib/ld-linux-riscv64-lp64d.so.1" \
	    -Wl,-rpath,"$(RV_SYSROOT)/lib" -Wl,-T,pie-image.ld -Wl,--no-as-needed \
	    $(abspath $(filter-out runtime/mem_zbb.c,$(wildcard runtime/*.c)) runtime/entry.S) mem_zbb.o pie-image.S -pthread -lm -lresolv -o "$(PIE_OUT)"

test-register-cache:
	$(MAKE) BUILD="$(BUILD)/register-cache" PROFILE_FIXTURE=1 test-pie

test-eager-flags:
	$(MAKE) BUILD="$(BUILD)/eager-flags" PROFILE_FIXTURE=1 FIXTURE_FLAGS=--eager-flags test-pie

test-block-layout:
	$(MAKE) BUILD="$(BUILD)/block-layout" PROFILE_FIXTURE=1 LAYOUT_FIXTURE=1 test-pie

ifeq ($(LAYOUT_FIXTURE),1)
FIXTURE_FLAGS = --eager-flags --layout-profile $(BUILD)/fixture.layout
endif

.PHONY: pie-fixture test-aot-lookup
pie-fixture: all
	"$(ARM_CROSS)as" -o "$(BUILD)/pie-arm.o" tests/pie.S
	"$(ARM_CROSS)ld" -pie -z now --eh-frame-hdr -rpath-link "$(ARM_SYSROOT)/lib" \
	    -dynamic-linker /lib/ld-linux-aarch64.so.1 -o "$(BUILD)/pie-arm" "$(BUILD)/pie-arm.o" \
	    "$(ARM_SYSROOT)/lib/libc.so.6" "$(ARM_SYSROOT)/lib/libm.so.6"

test-aot-lookup: pie-fixture
	python3 tests/test_aot_lookup.py "$(BUILD)" "$(ARM_CROSS)nm" "$(WORK)"

test-pie: pie-fixture
ifeq ($(PROFILE_FIXTURE),1)
	"$(ARM_CROSS)nm" "$(BUILD)/pie-arm" | awk ' \
	    { addr[$$3] = $$1 } \
	    END { \
	        ret = addr["profile_fixture_return"]; \
	        print ret, addr["profile_fixture_continuation"], 100; \
	        print ret, addr["profile_fixture_secondary"], 50; \
	        print ret, addr["profile_fixture_third"], 35; \
	        print ret, addr["profile_fixture_fourth"], 32; \
	        print addr["profile_fixture_call"], addr["emit"], 100; \
	    }' > "$(BUILD)/fixture.edges"
ifeq ($(LAYOUT_FIXTURE),1)
	"$(ARM_CROSS)nm" "$(BUILD)/pie-arm" | awk '{a[$$3]=$$1} END { \
	    print a["layout_fixture_branch"], a["layout_fixture_taken"], 1000; \
	    print a["layout_fixture_jump"], a["layout_fixture_return"], 900; \
	    print a["layout_page_split"], a["layout_page_middle"], 500; \
	}' > "$(BUILD)/fixture.layout"
	"$(ARM_CROSS)objdump" -d -j .text "$(BUILD)/pie-arm" | awk '$$NF == "<memcmp@plt>" && $$3 == "bl" { \
	    sub(/:$$/, "", $$1); print $$1, $$4, 50 }' >> "$(BUILD)/fixture.layout"
endif
	$(MAKE) BUILD="$(BUILD)" PIE_IN="$(BUILD)/pie-arm" PIE_OUT="$(BUILD)/pie-rv" PIE_FLAGS="--register-cache --branch-profile $(BUILD)/fixture.edges $(FIXTURE_FLAGS)" pie > "$(BUILD)/profile-build.txt"
	grep -Eq '^Profiled indirect branches 2$$' "$(BUILD)/profile-build.txt"
	grep -Eq '^Profiled extra targets 3$$' "$(BUILD)/profile-build.txt"
ifeq ($(LAYOUT_FIXTURE),1)
	grep -Eq '^Profiled layout edges 3$$' "$(BUILD)/profile-build.txt"
	grep -Eq '^Guarded direct memory call sites 1$$' "$(BUILD)/profile-build.txt"
	grep -Eq '^Hot code packed into 2 pages$$' "$(BUILD)/profile-build.txt"
endif
else
	$(MAKE) BUILD="$(BUILD)" PIE_IN="$(BUILD)/pie-arm" PIE_OUT="$(BUILD)/pie-rv" pie
endif
	"$(QEMU_ARM)" -L "$(ARM_SYSROOT)" "$(BUILD)/pie-arm" > "$(BUILD)/pie.arm.txt"
	$(RV_ENV) "$(QEMU_RV)" -cpu rv64,zba=true,zbb=true,zbs=true,zicond=true \
	    "$(BUILD)/pie-rv" > "$(BUILD)/pie.rv.txt"
	cmp "$(BUILD)/pie.arm.txt" "$(BUILD)/pie.rv.txt"
	@set -e; for op in c s r w z a f m; do \
	    "$(QEMU_ARM)" -cpu max,sve=off,sme=off \
	        -L "$(ARM_SYSROOT)" "$(BUILD)/pie-arm" $$op; \
	    $(RV_ENV) "$(QEMU_RV)" -cpu rv64,zba=true,zbb=true,zbs=true,zicond=true \
	        "$(BUILD)/pie-rv" $$op; \
	done

.PHONY: test-fp-leaf
test-fp-leaf: all
	"$(ARM_CROSS)as" -o "$(BUILD)/fp-leaf.o" tests/fp-leaf.S
	"$(ARM_CROSS)ld" -pie -z now --eh-frame-hdr -rpath-link "$(ARM_SYSROOT)/lib" \
	    -dynamic-linker /lib/ld-linux-aarch64.so.1 -o "$(BUILD)/fp-leaf-arm" \
	    "$(BUILD)/fp-leaf.o" "$(ARM_SYSROOT)/lib/libc.so.6"
	"$(ARM_CROSS)nm" "$(BUILD)/fp-leaf-arm" | awk ' \
	    { addr[$$3] = $$1 } \
	    END { print addr["hot_call"], addr["hot_leaf"], 100; \
	          print addr["loop_call"], addr["hot_leaf"], 200; \
	          print addr["rolling_call"], addr["rolling_leaf"], 300 }' > "$(BUILD)/fp-leaf.edges"
	$(MAKE) BUILD="$(BUILD)" PIE_IN="$(BUILD)/fp-leaf-arm" PIE_OUT="$(BUILD)/fp-leaf-rv" \
	    PIE_FLAGS="--register-cache --eager-flags --branch-profile $(BUILD)/fp-leaf.edges --layout-profile $(BUILD)/fp-leaf.edges" pie > "$(BUILD)/fp-leaf-build.log"
	"$(QEMU_ARM)" -L "$(ARM_SYSROOT)" "$(BUILD)/fp-leaf-arm" > "$(BUILD)/fp-leaf.arm.bin"
	$(RV_ENV) "$(QEMU_RV)" -cpu rv64,zba=true,zbb=true,zbs=true,zicond=true \
	    "$(BUILD)/fp-leaf-rv" > "$(BUILD)/fp-leaf.rv.bin"
	cmp "$(BUILD)/fp-leaf.arm.bin" "$(BUILD)/fp-leaf.rv.bin"
	$(RV_ENV) FFFF_AUDIO_BACKEND=soft "$(QEMU_RV)" -cpu rv64,zba=true,zbb=true,zbs=true,zicond=true \
	    "$(BUILD)/fp-leaf-rv" > "$(BUILD)/fp-leaf.soft.bin"
	cmp "$(BUILD)/fp-leaf.arm.bin" "$(BUILD)/fp-leaf.soft.bin"
	$(RV_ENV) FFFF_AUDIO_BACKEND=q26_model "$(QEMU_RV)" -cpu rv64,zba=true,zbb=true,zbs=true,zicond=true \
	    "$(BUILD)/fp-leaf-rv" > "$(BUILD)/fp-leaf.q26.bin"
	python3 tests/check-audio-hook.py "$(BUILD)/fp-leaf.arm.bin" "$(BUILD)/fp-leaf.q26.bin"
	grep -Fx 'Profiled FP leaves 2' "$(BUILD)/fp-leaf-build.log"
	grep -Fx 'Profiled FP loops 2' "$(BUILD)/fp-leaf-build.log"
	grep -Fx 'Profiled rolling stereo FIR loops 1' "$(BUILD)/fp-leaf-build.log"
	python3 tests/check-pie-hot.py "$(BUILD)" "$(BUILD)/fp-leaf.edges"

HOST_CC ?= gcc
.PHONY: test-audio-dsp
$(BUILD)/test-audio-dsp: tests/test_audio_dsp.c runtime/audio_hw_backend.c runtime/audio_hw_backend.h runtime/abi.h Makefile
	mkdir -p "$(BUILD)"
	$(HOST_CC) -std=c11 -O3 -Wall -Wextra -Werror -ffp-contract=off -pthread \
	    tests/test_audio_dsp.c runtime/audio_hw_backend.c -lm -o "$@"

test-audio-dsp: $(BUILD)/test-audio-dsp
	env -u FFFF_AUDIO_BACKEND "$<" --expect-soft
	FFFF_AUDIO_BACKEND=soft "$<" --expect-soft
	FFFF_AUDIO_BACKEND=uio_hw FFFF_AUDIO_UIO_DEV="$(BUILD)/nonexistent-uio" "$<" --expect-soft
	"$<"

.PHONY: test-optimizations
test-optimizations: all test-entry-fp
	"$(ARM_CROSS)as" -o "$(BUILD)/optimizations.o" tests/optimizations.S
	"$(ARM_CROSS)ld" -pie -z now -dynamic-linker /lib/ld-linux-aarch64.so.1 \
	    -rpath-link "$(ARM_SYSROOT)/lib" -o "$(BUILD)/optimizations-arm" "$(BUILD)/optimizations.o" "$(ARM_SYSROOT)/lib/libc.so.6"
	$(MAKE) BUILD="$(BUILD)" PIE_IN="$(BUILD)/optimizations-arm" PIE_OUT="$(BUILD)/optimizations-rv" \
	    PIE_FLAGS="--register-cache --eager-flags" pie > "$(BUILD)/optimizations-build.log"
	"$(QEMU_ARM)" -L "$(ARM_SYSROOT)" "$(BUILD)/optimizations-arm"
	$(RV_ENV) "$(QEMU_RV)" -cpu rv64,zba=true,zbb=true,zbs=true,zicond=true \
	    "$(BUILD)/optimizations-rv"
	python3 tests/check-optimizations.py "$(BUILD)" "$(ARM_CROSS)nm" "$(RV_CROSS)objdump"

.PHONY: test-entry-fp
test-entry-fp:
	mkdir -p "$(BUILD)"
	"$(RV_CROSS)gcc" -march=rv64gc -mabi=lp64d -static -nostdlib \
	    tests/entry-fp.S runtime/entry.S -o "$(BUILD)/test-entry-fp"
	$(RV_ENV) "$(QEMU_RV)" "$(BUILD)/test-entry-fp"
