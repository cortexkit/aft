#!/bin/sh
# Written here when AFT installs this script. A calling script's own HOME doesn't
# count: tests point it at a folder they made and delete that folder at the end.
account_home=@ACCOUNT_HOME@
home=@AFT_HOME@
# On a Mac, the same folders can also be named through here. Linux has no such folder.
mac_data_volume=/System/Volumes/Data

# Reduce names as written, without resolving symlinks. Write the result to
# path instead of stdout so trailing newlines in filenames survive.
reduce() {
    rest=$1 path= data_prefix=$mac_data_volume
    while :; do
        part=${rest%%/*}
        case $part in
            ''|.) ;;
            ..) path=${path%/*} ;;
            *) path=$path/$part ;;
        esac
        if [ -n "$data_prefix" ] && [ "$path" = "$data_prefix" ]; then
            path= data_prefix=
        fi
        case $rest in
            */*) rest=${rest#*/} ;;
            *) break ;;
        esac
    done
    path=${path:-/}
}

refuse() {
    rest=$1 display=
    while :; do
        case $rest in
            *[[:cntrl:]]*)
                part=${rest%%[[:cntrl:]]*}
                display=$display$part'?'
                rest=${rest#"$part"?}
                ;;
            *) break ;;
        esac
    done
    printf 'rm: "%s" is %s, so nothing was deleted. AFT checks every rm, because a path with an empty variable starts at /.\n' \
        "$display$rest" "$2" >&2
    exit 1
}

case $home in /*) reduce "$home"; home=$path ;; esac
case $account_home in /*) reduce "$account_home"; account_home=$path ;; esac
[ "$home" != "$account_home" ] || home=

# Most calls name files below the current folder. Unless that folder is / or a home
# folder, or lies above one, only an absolute name or one with ".." needs a look.
below=no
case ${PWD-} in
    /?*)
        reduce "$PWD"
        [ "$path" = / ] || below=yes
        for protected in "$home" "$account_home" "$mac_data_volume"; do
            case $protected in "$path"|"$path"/*) below=no ;; esac
        done
        ;;
esac

# An absolute name without "." or ".." parts is safe if it has more parts than a
# direct entry of a home folder. Reducing each of many thousand names takes seconds.
deep='/*/?*' rest=$account_home$home
while :; do
    case $rest in */*) rest=${rest#*/} deep="/*$deep" ;; *) break ;; esac
done

# Leave the original argv alone, including options between operands.
options=yes
home_children= account_children=
for word do
    case $options:$word in
        yes:--) options=no; continue ;;
        yes:-?*) continue ;;
    esac
    case $below:$word in
        yes:/*|yes:..|yes:../*|yes:*/..|yes:*/../*) ;;
        yes:*) continue ;;
    esac
    case $word in
        "$mac_data_volume"*|*//*|*/.|*/./*|*/..|*/../*) ;;
        $deep) continue ;;
    esac
    case $word in
        '') continue ;;
        /*) reduce "$word" ;;
        *) case ${PWD-} in /*) reduce "$PWD/$word" ;; *) continue ;; esac ;;
    esac
    case $path in
        /) refuse "$word" 'the whole computer' ;;
        /*/*) ;;
        *) [ ! -d "$path" ] || refuse "$word" 'a top folder of this computer' ;;
    esac
    for protected in "$home" "$account_home"; do
        [ -n "$protected" ] || continue
        case $protected in
            "$path"|"$path"/*) refuse "$word" 'the home folder or lies above it' ;;
        esac
        case $path in
            "${protected%/}/"*)
                name=${path#"${protected%/}/"}
                case $name in
                    */*) ;;
                    *)
                        if [ "$protected" = "$home" ]; then
                            home_children=$home_children/$name/
                        else
                            account_children=$account_children/$name/
                        fi
                        ;;
                esac
                ;;
        esac
    done
done

check_contents() {
    # Slash cannot occur within a filename. It separates names with spaces,
    # newlines and shell metacharacters without reinterpreting their bytes.
    case $2 in /*//*/*) ;; *) return ;; esac
    found=no
    for entry in "${1%/}"/*; do
        name=${entry##*/}
        case $2 in
            *"/$name/"*)
                # An unmatched glob stays literal. A real entry named "*"
                # (including a dangling link) still counts.
                if [ "$name" != '*' ] || [ -e "$entry" ] || [ -L "$entry" ]; then
                    found=yes
                fi
                ;;
            *) return ;;
        esac
    done
    [ "$found" != yes ] || refuse "${1%/}/*" 'everything in the home folder'
}
check_contents "$home" "$home_children"
check_contents "$account_home" "$account_children"

# Walk PATH explicitly: empty components name the current directory and
# comparing file identity prevents aliases of this script from recursing. The
# guard of another AFT version is skipped too, or the two would call each other.
rest=${PATH-}
while :; do
    dir=${rest%%:*}
    case $dir in
        */aft-guards/*) candidate= ;;
        /*) candidate=$dir/rm ;;
        '') candidate=./rm ;;
        *) candidate=./$dir/rm ;;
    esac
    if [ -f "$candidate" ] && [ -x "$candidate" ] && [ ! "$candidate" -ef "$0" ]; then
        exec "$candidate" "$@"
    fi
    case $rest in
        *:*) rest=${rest#*:} ;;
        *) break ;;
    esac
done
printf '%s\n' 'rm: AFT could not find another rm in PATH.' >&2
exit 127
