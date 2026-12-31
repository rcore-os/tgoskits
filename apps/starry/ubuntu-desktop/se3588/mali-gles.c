// Standalone hardware check. Run without a compositor on a Panthor render node.
#include <EGL/egl.h>
#include <EGL/eglext.h>
#include <GLES2/gl2.h>
#include <fcntl.h>
#include <gbm.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

enum { WIDTH = 256, HEIGHT = 192 };
static unsigned char image[HEIGHT][WIDTH][4];

static GLuint compile_shader(GLenum stage, const char *text)
{
    GLuint shader = glCreateShader(stage);
    if (!shader)
        return 0;
    glShaderSource(shader, 1, &text, NULL);
    glCompileShader(shader);
    GLint ok;
    glGetShaderiv(shader, GL_COMPILE_STATUS, &ok);
    if (!ok) {
        char message[512];
        glGetShaderInfoLog(shader, sizeof(message), NULL, message);
        fprintf(stderr, "shader failed %s\n", message);
        glDeleteShader(shader);
        return 0;
    }
    return shader;
}

static int draw(int pass)
{
    const char *renderer = (const char *)glGetString(GL_RENDERER);
    const char *version = (const char *)glGetString(GL_VERSION);
    if (!renderer || !version)
        return 1;
    printf("GL_RENDERER=%s GL_VERSION=%s\n", renderer, version);
    if (!strstr(renderer, "Mali-G610") || !strstr(renderer, "Panfrost"))
        return 1;

    GLuint vs = compile_shader(GL_VERTEX_SHADER,
        "attribute vec2 pos; void main() { gl_Position=vec4(pos,0.0,1.0); }");
    GLuint fs = compile_shader(GL_FRAGMENT_SHADER,
        "precision mediump float; uniform float cut;"
        "void main() { gl_FragColor=vec4(step(cut,gl_FragCoord.x),"
        "step(96.0,gl_FragCoord.y),0.0,1.0); }");
    if (!vs || !fs)
        return 1;
    GLuint prog = glCreateProgram();
    glAttachShader(prog, vs);
    glAttachShader(prog, fs);
    glBindAttribLocation(prog, 0, "pos");
    glLinkProgram(prog);
    GLint linked;
    glGetProgramiv(prog, GL_LINK_STATUS, &linked);
    if (!linked) {
        char message[512];
        glGetProgramInfoLog(prog, sizeof(message), NULL, message);
        fprintf(stderr, "link failed %s\n", message);
        return 1;
    }
    glUseProgram(prog);
    GLint cut = glGetUniformLocation(prog, "cut");

    GLuint texture, fb;
    glGenTextures(1, &texture);
    glBindTexture(GL_TEXTURE_2D, texture);
    glTexImage2D(GL_TEXTURE_2D, 0, GL_RGBA, WIDTH, HEIGHT, 0,
                 GL_RGBA, GL_UNSIGNED_BYTE, NULL);
    glGenFramebuffers(1, &fb);
    glBindFramebuffer(GL_FRAMEBUFFER, fb);
    glFramebufferTexture2D(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0,
                           GL_TEXTURE_2D, texture, 0);
    if (cut < 0 || glCheckFramebufferStatus(GL_FRAMEBUFFER) != GL_FRAMEBUFFER_COMPLETE)
        return 1;
    const GLfloat vertices[] = {-1, -1, 3, -1, -1, 3};
    glVertexAttribPointer(0, 2, GL_FLOAT, GL_FALSE, 0, vertices);
    glEnableVertexAttribArray(0);
    glViewport(0, 0, WIDTH, HEIGHT);
    for (int i = 0; i < 8; ++i) {
        int boundary = 13 + i * 29 + pass * 7;
        glUniform1f(cut, (GLfloat)boundary);
        glClearColor(0, 0, 1, 1);
        glClear(GL_COLOR_BUFFER_BIT);
        glDrawArrays(GL_TRIANGLES, 0, 3);
        glReadPixels(0, 0, WIDTH, HEIGHT, GL_RGBA, GL_UNSIGNED_BYTE, image);
        GLenum err = glGetError();
        if (err != GL_NO_ERROR) {
            fprintf(stderr, "GL error 0x%x frame=%d\n", err, i);
            return 1;
        }
        for (int y = 0; y < HEIGHT; ++y) {
            for (int x = 0; x < WIDTH; ++x) {
                const unsigned char *p = image[y][x];
                if (p[0] != (x >= boundary ? 255 : 0) || p[1] != (y >= 96 ? 255 : 0)
                    || p[2] != 0 || p[3] != 255) {
                    fprintf(stderr, "GLES mismatch frame=%d x=%d y=%d RGBA=%u,%u,%u,%u\n",
                            i, x, y, p[0], p[1], p[2], p[3]);
                    return 1;
                }
            }
        }
    }
    glDeleteFramebuffers(1, &fb);
    glDeleteTextures(1, &texture);
    glDeleteProgram(prog);
    glDeleteShader(vs);
    glDeleteShader(fs);
    puts("Mali-G610 GLES draw and readback OK 256x192 frames=8");
    return 0;
}

int main(void)
{
    setbuf(stdout, NULL);
    int fd = open("/dev/dri/renderD128", O_RDWR | O_CLOEXEC);
    if (fd < 0) {
        perror("Panthor render node");
        return 1;
    }
    struct gbm_device *gbm = gbm_create_device(fd);
    if (!gbm) {
        perror("gbm_create_device");
        close(fd);
        return 1;
    }
    EGLDisplay dpy = eglGetPlatformDisplay(EGL_PLATFORM_GBM_KHR, gbm, NULL);
    EGLContext ctx[2] = { EGL_NO_CONTEXT, EGL_NO_CONTEXT };
    int result = 1;
    if (dpy != EGL_NO_DISPLAY && eglInitialize(dpy, NULL, NULL)
        && eglBindAPI(EGL_OPENGL_ES_API)) {
        EGLint attribs[] = {EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE};
        // Keep two independent contexts alive, then return to the first.
        // Xorg can create an auxiliary context after the initial draw.
        for (int pass = 0; pass < 3; ++pass) {
            int index = pass % 2;
            if (pass < 2)
                ctx[index] = eglCreateContext(dpy, EGL_NO_CONFIG_KHR, EGL_NO_CONTEXT, attribs);
            if (ctx[index] == EGL_NO_CONTEXT ||
                !eglMakeCurrent(dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, ctx[index])) {
                fprintf(stderr, "EGL context %d error 0x%x\n", index, eglGetError());
                break;
            }
            if (draw(pass))
                break;
            if (pass == 2) {
                puts("Mali-G610 GLES context switch OK");
                result = 0;
            }
        }
        eglMakeCurrent(dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
        for (int i = 1; i >= 0; --i)
            if (ctx[i] != EGL_NO_CONTEXT)
                eglDestroyContext(dpy, ctx[i]);
        eglTerminate(dpy);
    } else {
        fprintf(stderr, "EGL display error 0x%x\n", eglGetError());
    }
    gbm_device_destroy(gbm);
    close(fd);
    return result;
}
