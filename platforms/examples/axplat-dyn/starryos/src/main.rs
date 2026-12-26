#![no_std]
#![no_main]

extern crate axplat_arch as _;

axplat_dyn::entry!(starryos::start, starryos::start_secondary);
