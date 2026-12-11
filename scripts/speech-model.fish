#!/usr/bin/env fish

set commit 323ca6982c2238f9a7dd728e769dce09e1bcb908
set here (path dirname (path resolve (status filename)))
set target "$HOME/Library/Application Support/mimi/models/gigaam-v4"

for tool in uv git say afconvert
    if not command -q $tool
        echo "speech-model: $tool is not installed" >&2
        exit 1
    end
end

for voice in Milena Samantha
    if not say -v '?' | string match -q -r "^$voice "
        echo "speech-model: the voice $voice is not installed. The test clip is spoken with it: add it in System Settings, under Spoken Content." >&2
        exit 1
    end
end

mkdir -p (path dirname $target)
if not mkdir "$target.building" 2>/dev/null
    echo "speech-model: $target.building exists. Another build is running, or one was interrupted: remove it then." >&2
    exit 1
end
set work (mktemp -d)
function cleanup --on-event fish_exit
    rm -rf $work "$target.building"
end
if test -e $target
    echo "speech-model: $target exists. Remove it to build the model again." >&2
    exit 1
end

git clone --quiet https://github.com/salute-developers/GigaAM.git $work/GigaAM
and git -C $work/GigaAM checkout --quiet $commit
and uv venv --quiet --python 3.12 $work/venv
and uv pip install --quiet --python $work/venv/bin/python -r $here/speech-model/requirements.txt -e $work/GigaAM
or exit 1

say -v Milena -o $work/ru.aiff "Добрый день, коллеги. Сегодня мы обсуждаем план выпуска на следующую неделю. Сначала посмотрим на открытые задачи, потом на сроки. Если тесты пройдут в среду, релиз выйдет в пятницу. Есть вопросы по первому пункту? Хорошо, тогда идем дальше."
and say -v Samantha -o $work/en.aiff "Thanks everyone. Let me share the numbers for the last sprint. We closed twelve tickets, and three are still in review. The deployment is planned for Friday morning."
and afconvert -f WAVE -d LEI16@16000 -c 1 $work/ru.aiff $work/ru.wav
and afconvert -f WAVE -d LEI16@16000 -c 1 $work/en.aiff $work/en.wav
or exit 1

$work/venv/bin/python -I $here/speech-model/build.py $work $commit "$target.building"
and mv "$target.building" $target
or exit 1
echo "speech-model: the model is in $target"
