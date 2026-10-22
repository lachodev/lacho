.section .text.lacho_thread_start,"",@
.globl lacho_thread_start
.type lacho_thread_start,@function
lacho_thread_start:
    .functype lacho_thread_start (i32) -> ()
    .functype __wasm_task_hook (i32) -> ()
    .functype lacho_thread_body (i32) -> ()

    # The component runtime enters this with no linear-memory stack.
    # Async start allocates one and installs thread-local storage.
    i32.const 2
    call __wasm_task_hook
    local.get 0
    call lacho_thread_body
    i32.const 5
    call __wasm_task_hook
    end_function
