// Copyright 2023 The Go Authors. All rights reserved.
// Use of this source code is governed by a BSD-style
// license that can be found in the LICENSE file.

package runtime

import "unsafe"

// Lacho: engines on the app's shared memory (SQLite, Valkey, Postgres, each on
// its own thread) grow it with their own allocators, concurrently with Go. Every mem_sbrk.go path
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
	n = memRound(n)
	for {
		bl := bloc
		if bl+n <= blocMax {
			bloc += n
			return unsafe.Pointer(bl)
		}
		grow := (bl + n - blocMax) / physPageSize
		size := growMemory(int32(grow))
		if size < 0 {
			return nil
		}
		if uintptr(size)*physPageSize == blocMax {
			resetMemoryDataView()
			blocMax = bl + n
			bloc += n
			return unsafe.Pointer(bl)
		}
		// An engine on another thread grew the shared memory between the
		// sync and this grow. Ours are the pages after its: continue there
		// (our old tail [bl, blocMax) cannot be extended any more).
		resetMemoryDataView()
		start := uintptr(size) * physPageSize
		bloc = start
		blocMax = start + grow*physPageSize
	}
}

// Implemented in src/runtime/sys_wasm.s
func growMemory(pages int32) int32
func currentMemory() int32
