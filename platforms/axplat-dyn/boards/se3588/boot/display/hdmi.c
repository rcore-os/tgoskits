#include <common.h>
#include <linux/hdmi.h>
#include <linux/compat.h>
#include <malloc.h>
#include <video.h>
#include <dm.h>
#include <dm/device-internal.h>
#include <dm/lists.h>
#include <dm/root.h>
#include <dm/of_access.h>
#include <asm/gpio.h>
#include "rockchip_display.h"
#include "rockchip_crtc.h"
#include "rockchip_connector.h"
DECLARE_GLOBAL_DATA_PTR;
extern int display_logo(struct display_state *);
extern int _dm_gpio_free(struct udevice *, uint);

#define CHECK(expr) do {                      \
    if (!(expr)) {                            \
        printf("HDMI stop %d\n", __LINE__);   \
        return 1;                             \
    }                                         \
} while (0)
#define CALL(expr) do {                                \
    int rc = (expr);                                   \
    if (rc) {                                          \
        printf("HDMI rc %d at %d\n", rc, __LINE__);    \
        return 1;                                      \
    }                                                  \
} while (0)

/* The host checks the firmware text before invoking this one-shot entry. */
__attribute__((section(".text.entry"))) int hdmi_start(int argc, char **argv)
{
    if (gd->relocaddr != 0xedc11000 || (ulong)gd->fdt_blob != 0x8300000)
        return 2;

    /* Update only the live tree. Keep the original FDT intact. */
    struct device_node *phy = (struct device_node *)ofnode_to_np(
        ofnode_path("/hdmiphy@fed60000"));
    ofnode hd = ofnode_path("/hdmi@fde80000");
    const struct device_node *h = ofnode_to_np(hd);
    CHECK(h && phy && !phy->child && !of_find_node_by_phandle(0xf001));
    int n;
    struct property *clk = of_find_property(h, "clocks", &n);
    CHECK(clk && n == 80);
    u32 *copy = calloc(20, 4);
    struct device_node *child = calloc(1, sizeof(*child));
    struct property *cells = calloc(1, sizeof(*cells));
    CHECK(copy && child && cells);
    memcpy(copy, clk->value, 80);
    CHECK(be32_to_cpu(copy[19]) == phy->phandle);
    cells->name = "#clock-cells";
    cells->length = 4;
    cells->value = calloc(1, 4);
    CHECK(cells->value);
    child->name = "clk-port";
    child->full_name = "/hdmiphy@fed60000/clk-port";
    child->parent = phy;
    child->properties = cells;
    child->phandle = 0xf001;
    copy[19] = cpu_to_be32(child->phandle);
    phy->child = child;
    clk->value = copy;

    struct udevice *p, *d, *v, *g;
    CALL(device_bind_driver_to_node(dm_root(), "rockchip_hdptx_phy_hdmi",
                                    "hdmiphy@fed60000", np_to_ofnode(phy), &p));
    CALL(device_probe(p));
    printf("HDMI PHY ready\n");

    /* The first failed HDMI probe may still own the enable GPIO. */
    const u32 *pins = of_get_property(h, "enable-gpios", &n);
    CHECK(pins && n == 12 && be32_to_cpu(pins[1]) == 9);
    CALL(uclass_get_device_by_ofnode(UCLASS_GPIO,
        np_to_ofnode(of_find_node_by_phandle(be32_to_cpu(pins[0]))), &g));
    struct gpio_dev_priv *gp = dev_get_uclass_priv(g);
    CHECK(gp && gp->gpio_count > 9 && gp->name);
    if (gp->name[9]) {
        printf("GPIO owner %s\n", gp->name[9]);
        CHECK(!strcmp(gp->name[9], "hdmi@fde80000.enable-gpios") ||
              !strcmp(gp->name[9], "hdmi.enable-gpios"));
        CALL(_dm_gpio_free(g, 9));
    }
    CALL(uclass_get_device_by_ofnode(UCLASS_DISPLAY, hd, &d));

    /* Use VP0 and its existing plane assignment. Leave VP3 alone. */
    struct display_state *s = calloc(1, sizeof(*s));
    CHECK(s);
    s->node = ofnode_path("/display-subsystem/route/route-hdmi0");
    s->blob = gd->fdt_blob;
    struct rockchip_connector *conn = get_rockchip_connector_by_device(d);
    CHECK(conn && ofnode_valid(s->node));
    conn->phy = (void *)dev_get_driver_data(p);
    s->conn_state.connector = conn;
    s->conn_state.type = conn->type;
    s->conn_state.overscan.left_margin = s->conn_state.overscan.right_margin = 100;
    s->conn_state.overscan.top_margin = s->conn_state.overscan.bottom_margin = 100;
    s->crtc_state.node = ofnode_path("/vop@fdd90000");
    CALL(uclass_get_device_by_ofnode(UCLASS_VIDEO_CRTC, s->crtc_state.node, &v));
    s->crtc_state.dev = v;
    s->crtc_state.crtc = (void *)dev_get_driver_data(v);
    s->crtc_state.ports_node = (struct device_node *)ofnode_to_np(
        ofnode_path("/vop@fdd90000/ports"));
    CHECK(conn->phy && s->crtc_state.crtc && s->crtc_state.ports_node);
    CALL(rockchip_connector_pre_init(s));
    s->crtc_state.crtc->vps[0].output_type = conn->type;
    s->logo.mem = (void *)0x30000000;
    s->logo.width = 1920;
    s->logo.height = 1080;
    s->logo.bpp = 32;
    printf("HDMI mode setup\n");
    CALL(display_logo(s));
    printf("HDMI %dx%d enabled=%d\n", s->conn_state.mode.crtc_hdisplay,
           s->conn_state.mode.crtc_vdisplay, s->is_enable);
    return !s->is_enable;
}
