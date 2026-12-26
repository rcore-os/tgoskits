//! The platform owns the executable and chooses one application at link time.

axplat_dyn::entry!(arceos::start_std, arceos::start_secondary);

fn main() {
    application::run();
}

#[cfg(feature = "app-arceos-arce-agent")]
use arceos_arce_agent as application;
#[cfg(feature = "app-arceos-axtest-sg2002-usb-msc")]
use arceos_axtest_sg2002_usb_msc as application;
#[cfg(feature = "app-arceos-component-bench")]
use arceos_component_bench as application;
#[cfg(feature = "app-arceos-helloworld")]
use arceos_helloworld as application;
#[cfg(feature = "app-arceos-httpclient")]
use arceos_httpclient as application;
#[cfg(feature = "app-arceos-httpserver")]
use arceos_httpserver as application;
#[cfg(feature = "app-arceos-io-test")]
use arceos_io_test as application;
#[cfg(feature = "app-arceos-ivshmem-publisher")]
use arceos_ivshmem_publisher as application;
#[cfg(feature = "app-arceos-ivshmem-subscriber")]
use arceos_ivshmem_subscriber as application;
#[cfg(feature = "app-arceos-pci-memory-test")]
use arceos_pci_memory_test as application;
#[cfg(feature = "app-arceos-scheduler-latency-bench")]
use arceos_scheduler_latency_bench as application;
#[cfg(feature = "app-arceos-shell")]
use arceos_shell as application;
#[cfg(feature = "app-arceos-thread-test")]
use arceos_thread_test as application;
#[cfg(feature = "app-arceos-tokio-test")]
use arceos_tokio_test as application;
#[cfg(feature = "app-arceos-virtio-blk-test")]
use arceos_virtio_blk_test as application;
#[cfg(feature = "app-arceos-virtio-net-peer")]
use arceos_virtio_net_peer as application;
#[cfg(feature = "app-task-switch")]
use task_switch as application;
