// Copyright (c) 2026 Omnira CJSC
// Author: Tunjay Akbarli
// Date: November 6, 2026
//
// Functionality:
//   - The Go programs of the task benchmarks, printing the same
//     `name nanoseconds check` lines as the Codira host. The thread count
//     comes from GOMAXPROCS.
package main

import (
	"fmt"
	"runtime"
	"strconv"
	"sync"
	"time"
)

func mix(i int64) int64 {
	x := i*2654435761 + 1
	x ^= x >> 13
	x *= 1274126177
	return x ^ (x >> 16)
}

func burn(seed, iterations int64) int64 {
	x := seed*2 + 1
	for i := int64(0); i < iterations; i++ {
		x ^= x << 13
		x ^= x >> 7
		x ^= x << 17
	}
	return x
}

// n goroutines, each writing its index into a slot, joined by a WaitGroup.
func spawnJoin(n int64) int64 {
	slots := make([]int64, n)
	var wg sync.WaitGroup
	wg.Add(int(n))
	for i := int64(0); i < n; i++ {
		go func(i int64) {
			slots[i] = i
			wg.Done()
		}(i)
	}
	wg.Wait()
	var total int64
	for _, x := range slots {
		total += x
	}
	return total
}

// 64 goroutines each fill a chunk of the result slice.
func fanOutMap(n, chunks int64) int64 {
	all := make([]int64, n)
	var wg sync.WaitGroup
	wg.Add(int(chunks))
	for c := int64(0); c < chunks; c++ {
		go func(lo, hi int64) {
			for i := lo; i < hi; i++ {
				all[i] = mix(i)
			}
			wg.Done()
		}(n*c/chunks, n*(c+1)/chunks)
	}
	wg.Wait()
	var check int64
	for i, x := range all {
		check ^= x + int64(i)
	}
	return check
}

func pipeline(n int64) int64 {
	ch := make(chan int64, 64)
	go func() {
		for i := int64(0); i < n; i++ {
			ch <- i
		}
	}()
	var total int64
	for i := int64(0); i < n; i++ {
		total += <-ch
	}
	return total
}

func compute(tasks, iterations int64) int64 {
	results := make([]int64, tasks)
	var wg sync.WaitGroup
	wg.Add(int(tasks))
	for t := int64(0); t < tasks; t++ {
		go func(t int64) {
			results[t] = burn(t, iterations)
			wg.Done()
		}(t)
	}
	wg.Wait()
	var check int64
	for _, x := range results {
		check += x
	}
	return check
}

// Producer/consumer with strings over a buffered channel of 64.
func stringsPipeline(n int64) int64 {
	ch := make(chan string, 64)
	go func() {
		for i := int64(0); i < n; i++ {
			ch <- "item-" + strconv.FormatInt(i, 10)
		}
	}()
	var total int64
	for i := int64(0); i < n; i++ {
		total += int64(len(<-ch))
	}
	return total
}

func fold(parts [][]int64) int64 {
	var check, index int64
	for _, part := range parts {
		for _, x := range part {
			check ^= x + index
			index++
		}
	}
	return check
}

// Fan-out/fan-in returning slices: each goroutine makes its own slice.
func fanInArrays(tasks, perTask int64) int64 {
	parts := make([][]int64, tasks)
	var wg sync.WaitGroup
	wg.Add(int(tasks))
	for t := int64(0); t < tasks; t++ {
		go func(t int64) {
			out := make([]int64, 0, perTask)
			for k := int64(0); k < perTask; k++ {
				out = append(out, mix(t*perTask+k))
			}
			parts[t] = out
			wg.Done()
		}(t)
	}
	wg.Wait()
	return fold(parts)
}

type particle struct{ id, a, b int64 }

func score(p *particle) int64 { return mix(p.a^(p.b*31)) + p.id }

// Parallel map over heap objects (pointers), one goroutine per chunk,
// rounds times over objects built once.
func parMapObjects(n, chunks, rounds int64) int64 {
	ps := make([]*particle, 0, n)
	for i := int64(0); i < n; i++ {
		ps = append(ps, &particle{id: i, a: i*7 + 3, b: i % 1000})
	}
	var total int64
	for r := int64(0); r < rounds; r++ {
		parts := make([][]int64, chunks)
		var wg sync.WaitGroup
		wg.Add(int(chunks))
		for c := int64(0); c < chunks; c++ {
			go func(c int64) {
				chunk := ps[n*c/chunks : n*(c+1)/chunks]
				out := make([]int64, 0, len(chunk))
				for _, p := range chunk {
					out = append(out, score(p))
				}
				parts[c] = out
				wg.Done()
			}(c)
		}
		wg.Wait()
		total = total*31 + fold(parts)
	}
	return total
}

type job struct{ id, acc int64 }

// A pipeline of *job over buffered channels of 64, one goroutine per stage.
func objectPipeline(n int64) int64 {
	a := make(chan *job, 64)
	b := make(chan *job, 64)
	c := make(chan *job, 64)
	go func() {
		for i := int64(0); i < n; i++ {
			a <- &job{id: i}
		}
	}()
	stage := func(from, to chan *job, factor int64) {
		for i := int64(0); i < n; i++ {
			j := <-from
			j.acc = j.acc*factor + mix(j.id)
			to <- j
		}
	}
	go stage(a, b, 3)
	go stage(b, c, 5)
	var check int64
	for i := int64(0); i < n; i++ {
		j := <-c
		check ^= j.acc + j.id
	}
	return check
}

// Slices built by the spawner and handed to goroutines that sum them.
func moveArrays(tasks, perTask int64) int64 {
	sums := make([]int64, tasks)
	var wg sync.WaitGroup
	wg.Add(int(tasks))
	for t := int64(0); t < tasks; t++ {
		xs := make([]int64, 0, perTask)
		for k := int64(0); k < perTask; k++ {
			xs = append(xs, mix(t*perTask+k))
		}
		go func(t int64, xs []int64) {
			var s int64
			for _, x := range xs {
				s += x
			}
			sums[t] = s
			wg.Done()
		}(t, xs)
	}
	wg.Wait()
	var check int64
	for _, s := range sums {
		check = check*31 + s
	}
	return check
}

func timeIt(name string, f func() int64) {
	f()
	// As the Codira host does: earlier workloads' garbage is collected first.
	runtime.GC()
	start := time.Now()
	check := f()
	fmt.Printf("%s %d %d\n", name, time.Since(start).Nanoseconds(), check)
}

func main() {
	timeIt("spawn_join_100k", func() int64 { return spawnJoin(100_000) })
	timeIt("fan_out_map_1m", func() int64 { return fanOutMap(1_000_000, 64) })
	timeIt("pipeline_1m", func() int64 { return pipeline(1_000_000) })
	timeIt("compute_64x4m", func() int64 { return compute(64, 4_000_000) })
	timeIt("strings_pipeline_1m", func() int64 { return stringsPipeline(1_000_000) })
	timeIt("fan_in_arrays_64x16k", func() int64 { return fanInArrays(64, 16_384) })
	timeIt("par_map_objects_1m_x10", func() int64 { return parMapObjects(1_000_000, 64, 10) })
	timeIt("build_objects_1m", func() int64 { return parMapObjects(1_000_000, 64, 0) })
	timeIt("object_pipeline_200k", func() int64 { return objectPipeline(200_000) })
	timeIt("move_arrays_64x16k", func() int64 { return moveArrays(64, 16_384) })
}
