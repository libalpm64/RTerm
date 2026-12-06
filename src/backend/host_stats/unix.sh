# Run in a separate, non-interactive shell. Emit only aggregate values.
export LC_ALL=C
os=$(uname -s) || exit 1
printf 'os=%s\n' "$os"

case "$os" in
    Linux)
        awk '/^MemTotal:/ { total=$2 } /^MemAvailable:/ { avail=$2 }
             END { if (total && avail != "") printf "ram=%.0f %.0f\n", total-avail, total }' /proc/meminfo
        awk 'NR == 1 { printf "uptime=%.0f\n", int($1) }' /proc/uptime
        # Guest time is already included in user/nice. Count iowait as idle.
        cpu_times() {
            awk '/^cpu / { for (i=2; i<=9; i++) total+=$i; printf "%.0f %.0f\n", total, $5+$6; exit }' /proc/stat
        }
        before=$(cpu_times)
        sleep 1
        after=$(cpu_times)
        printf '%s\n' "$before" "$after" | awk '
            NR == 1 { total=$1; idle=$2 }
            NR == 2 && $1>total { printf "cpu=%.0f\n", 100*(1-($2-idle)/($1-total)) }'
        ;;
    Darwin)
        total=$(sysctl -n hw.memsize)
        vm_stat | awk -v total="$total" '
            /page size of/ { page=$(NF-1) }
            /^Pages (free|inactive|speculative):/ { avail+=$NF }
            END { if (page && total) printf "ram=%.0f %.0f\n", (total-avail*page)/1024, total/1024 }'
        sysctl -n kern.boottime | awk -v now="$(date +%s)" '
            /sec =/ { gsub(/,/, "", $4); if ($4>0) printf "uptime=%.0f\n", now-$4 }'
        top -l 2 -s 1 -n 0 | awk '/^CPU usage:/ && $NF=="idle" { idle=$(NF-1); seen++ }
            END { if (seen>=2) printf "cpu=%.0f\n", 100-idle }'
        ;;
esac
