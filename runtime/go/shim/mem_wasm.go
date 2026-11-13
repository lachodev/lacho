// Copyright 2023 The Go Authors. All rights reserved.
// Use of this source code is governed by a BSD-style
// license that can be found in the LICENSE file.

package runtime

import "unsafe"

// Lacho: engines merged into this module (SQLite, Valkey, Postgres) grow the
// shared linear memory with their own allocators. Every mem_sbrk.go path
// calls lachoSyncBloc under memlock before it reads bloc, so pages an engine
// grew are never handed out; sbrk then keeps its stock contract (returns the
// old bloc, contiguous).
func lachoSyncBloc() {
	if cur := uintptr(currentMemory()) * physPageSize; cur > blocMax {
		// Our tail [bloc, blocMax) cannot be extended contiguously any more;
		// it stays unused. Continue at the true end of memory.
		bloc = cur
		blocMax = cur
	}
}

func sbrk(n uintptr) unsafe.Pointer {
	bl := bloc
	n = memRound(n)
	if bl+n > blocMax {
		grow := (bl + n - blocMax) / physPageSize
		size := growMemory(int32(grow))
		if size < 0 {
			return nil
		}
		if uintptr(size)*physPageSize != blocMax {
			// Someone grew memory since lachoSyncBloc: never hand out
			// foreign pages.
			return nil
		}
		resetMemoryDataView()
		blocMax = bl + n
	}
	bloc += n
	return unsafe.Pointer(bl)
}

// Implemented in src/runtime/sys_wasm.s
func growMemory(pages int32) int32
func currentMemory() int32
