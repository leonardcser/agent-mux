#include <dirent.h>
#include <signal.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

/* Like smelt, each session publishes an idle status for its PID. The tests'
 * statuses, printed last, take precedence. */
static void sessions_dir(char *out, size_t size) {
    snprintf(out, size, "%s.sessions", getenv("AGENT_MUX_TEST_STATUSES"));
}

static void publish(const char *session) {
    char dir[4096], path[4200];
    sessions_dir(dir, sizeof(dir));
    mkdir(dir, 0700);
    snprintf(path, sizeof(path), "%s/%d", dir, (int)getpid());
    FILE *f = fopen(path, "w");
    if (!f) exit(1);
    if (session)
        fprintf(f, "{\"pid\":%d,\"state\":\"idle\",\"session\":{\"id\":\"%s\"}}", (int)getpid(), session);
    else
        fprintf(f, "{\"pid\":%d,\"state\":\"idle\",\"session\":{\"id\":\"%d\"}}", (int)getpid(), (int)getpid());
    fclose(f);
}

static int status(void) {
    char text[65536];
    FILE *f = fopen(getenv("AGENT_MUX_TEST_STATUSES"), "r");
    if (!f) return 1;
    size_t n = fread(text, 1, sizeof(text) - 1, f);
    fclose(f);
    text[n] = 0;
    char *open = strchr(text, '['), *close = strrchr(text, ']');
    if (!open || !close || close < open) return 1;
    *close = 0;

    char dir[4096], path[4400];
    sessions_dir(dir, sizeof(dir));
    const char *separator = "";
    putchar('[');
    DIR *d = opendir(dir);
    for (struct dirent *e; d && (e = readdir(d));) {
        if (e->d_name[0] == '.') continue;
        snprintf(path, sizeof(path), "%s/%s", dir, e->d_name);
        FILE *s = fopen(path, "r");
        if (!s) continue;
        fputs(separator, stdout);
        int c;
        while ((c = fgetc(s)) != EOF) putchar(c);
        fclose(s);
        separator = ",";
    }
    if (d) closedir(d);
    if (strspn(open + 1, " \t\r\n") != strlen(open + 1)) printf("%s%s", separator, open + 1);
    puts("]");
    return 0;
}

int main(int argc, char **argv) {
    if (argc > 1 && strcmp(argv[1], "status") == 0) return status();
    const char *self = argv[0], *session = NULL;
    if (argc > 2 && strcmp(argv[1], "--resume") == 0) {
        session = argv[2];
        argv += 2;
        argc -= 2;
    }
    /* Tools, such as `smelt diff`, are not sessions. */
    int tool = argc > 1 && (strcmp(argv[1], "diff") == 0 || strcmp(argv[1], "nested-child") == 0);
    if (!tool) publish(session);
    if (argc > 1 && strcmp(argv[1], "nested-child") == 0) {
        for (;;) pause();
    }
    printf("preview-%s\n", argc > 1 ? argv[1] : "agent");
    fflush(stdout);
    if (argc > 1 && strcmp(argv[1], "nested-parent") == 0) {
        pid_t child = 0;
        int command;
        while ((command = getchar()) != EOF) {
            if (command == 's' && child == 0) {
                child = fork();
                if (child < 0) return 1;
                if (child == 0) {
                    execl(self, self, "nested-child", (char *)NULL);
                    _exit(1);
                }
                puts("child-running");
                fflush(stdout);
            } else if (command == 'x' && child > 0) {
                kill(child, SIGTERM);
                waitpid(child, NULL, 0);
                child = 0;
                puts("child-stopped");
                fflush(stdout);
            }
        }
    }
    if (argc > 2) {
        char previous[4096] = "", text[4096];
        for (;;) {
            FILE *f = fopen(argv[2], "r");
            if (f) {
                size_t n = fread(text, 1, sizeof(text) - 1, f);
                text[n] = 0;
                fclose(f);
                if (strcmp(text, previous) != 0) {
                    printf("\033[2J\033[H%s", text);
                    fflush(stdout);
                    strcpy(previous, text);
                }
            }
            usleep(5000);
        }
    }
    for (;;) pause();
}
