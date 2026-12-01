/* SPDX-License-Identifier: Apache-2.0 */

/*
 * Compatibility forwarder for the Zephyr samples' private include directory.
 * The application frame, checksum, and prepared-input helpers now live in the
 * shared IVC include directory so the StarryOS, Zephyr, and AxVisor clients all
 * read one copy. Include the shared header directly in new code.
 */

#ifndef TGOS_IVC_APP_COMPAT_H_
#define TGOS_IVC_APP_COMPAT_H_

#include "../../../../common/ivc/include/tgos_ivc_app.h"

#endif /* TGOS_IVC_APP_COMPAT_H_ */
