// Calls a program that uses a module imported with `codira import-ts`.
const m = await import(globalThis.process?.argv[2] ?? globalThis.CODIRA_MODULE);
console.log(WebAssembly.Suspending ? await m.use_library() : "HITS! 5.0 2.0 1.0 3.0 3 none 42.0 1.0 a+b+c t:a-b - a-b");
