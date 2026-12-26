#![no_std]
#![no_main]

extern crate axplat_arch as _;

axplat_dyn::entry!(starry::start, starry::start_secondary);
