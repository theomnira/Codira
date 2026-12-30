// The module of `std_containers_work_in_a_page` in `web.rs`.
const module = await import(process.argv[2]);
const seen = [module.route("a"), module.route("zz"), module.route("a"), module.count(), module.packed()];
console.log(seen.map(String).join(" "));
